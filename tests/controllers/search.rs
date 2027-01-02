use crate::http_stub::{keyword_provider, unavailable_provider};
use crate::requests::boot_request;
use crate::requests::boot_request_with;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use crate::requests::jobs::{embedded_notes, wait_embedded};
use crate::workers::query_embedding::harness::{
    boot_with_query_worker, boot_with_query_worker_and_drain,
};
use axum::http::StatusCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::sync::Arc;
use std::time::Duration;
use yorishiro::App;
use yorishiro::models::entity_entities;
use yorishiro::models::query_embedding_requests;
use yorishiro::services::embedding::EmbeddingProvider;
mod mcp;

async fn rows_left(ctx: &loco_rs::app::AppContext, workspace_id: uuid::Uuid) -> u64 {
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    query_embedding_requests::Entity::find()
        .filter(query_embedding_requests::Column::WorkspaceId.eq(workspace_id))
        .count(&ctx.db)
        .await
        .expect("count requests")
}

fn titles(response: &serde_json::Value) -> Vec<String> {
    response["hits"]
        .as_array()
        .expect("search hits")
        .iter()
        .map(|hit| hit["entity"]["data"]["title"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one document is rejected, observed over both transports, and recovered by retrying its embedding"
)]
async fn search_reports_a_failed_document_embedding_until_it_recovers() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::{Json, Router, response::IntoResponse, routing::post};
    use loco_rs::task::Vars;
    use sea_orm::PaginatorTrait;
    use serde_json::{Value, json};
    use yorishiro::models::queue_job_lifecycles::{Column, Entity, LifecycleStatus};

    use yorishiro::workers::embedding_sync::{EmbeddingSyncArgs, WorkerClass, enqueue_for_class};

    // Reject a document that exceeds the stub's input limit while accepting the short query.
    let reject_long = Arc::new(AtomicBool::new(true));
    let reject = reject_long.clone();
    let server = crate::http_stub::HttpStub::start(Router::new().route(
        "/embeddings",
        post(move |Json(body): Json<Value>| {
            let reject = reject.load(Ordering::Relaxed);
            async move {
                let inputs = body["input"].as_array().expect("embedding inputs");
                if reject && inputs.iter().any(|text| text.as_str().unwrap().len() > 64) {
                    return (StatusCode::BAD_REQUEST, "input exceeds the context length")
                        .into_response();
                }
                crate::http_stub::embeddings(&body, |_| vec![1.0; 768]).into_response()
            }
        }),
    ))
    .await;
    let provider = Arc::new(crate::http_stub::openai_provider(
        &server.url,
        "limited-input",
        768,
    ));
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let search = async || {
            let response = request
                .get("/api/search?query_text=alpha")
                .add_header("Authorization", &auth)
                .add_header("x-workspace-id", tenant.workspace_id.to_string())
                .await;
            response.assert_status_ok();
            response.json::<Value>()
        };
        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let mcp_search = async || {
            let response = super::mcp::call_tool(
                &request,
                &session,
                &tenant.api_key,
                "search_entities",
                json!({"query_text":"alpha","filter":{"title":"no match"}}),
            )
            .await;
            super::mcp::tool_result_json(&response)
        };
        assert_eq!(search().await["index"]["has_failed_embeddings"], false);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &crate::requests::fixtures::note_schema("bounded-input", true),
        )
        .await;
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"title":"alpha ".repeat(64)}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let entity_id = created.json::<entity_entities::EntityRecord>().id;
        let wait_for_failures = async |count| {
            crate::requests::jobs::wait_until(
                "document embedding failures to be recorded",
                Duration::from_secs(15),
                || async {
                    let failed = Entity::find()
                        .filter(Column::WorkspaceId.eq(tenant.workspace_id))
                        .filter(Column::JobName.eq("embedding_sync"))
                        .filter(Column::Status.eq(LifecycleStatus::Failed.as_db_str()))
                        .count(&ctx.db)
                        .await
                        .unwrap();
                    (failed == count).then_some(())
                },
            )
            .await;
        };
        wait_for_failures(1).await;

        for body in [search().await, mcp_search().await] {
            assert_eq!(body["index"]["indexing"], false, "{body}");
            assert_eq!(body["index"]["has_failed_embeddings"], true, "{body}");
            assert_eq!(body["hits"], json!([]), "{body}");
        }

        let other =
            crate::requests::fixtures::rest_create_workspace(&request, &tenant.api_key).await;
        let isolated = request
            .get("/api/search?query_text=alpha")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", other.to_string())
            .await;
        isolated.assert_status_ok();
        assert_eq!(
            isolated.json::<Value>()["index"]["has_failed_embeddings"],
            false
        );
        request
            .delete(&format!("/api/workspaces/{other}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);

        reject_long.store(false, Ordering::Relaxed);
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"resync_embeddings".to_owned()),
            &Vars::from_cli_args(vec![(
                "workspace_id".into(),
                tenant.workspace_id.to_string(),
            )]),
        )
        .await
        .unwrap();
        crate::requests::jobs::wait_until(
            "document re-embedding to complete",
            Duration::from_secs(15),
            || async {
                Entity::find()
                    .filter(Column::WorkspaceId.eq(tenant.workspace_id))
                    .filter(Column::JobName.eq("embedding_sync"))
                    .filter(Column::Status.eq(LifecycleStatus::Completed.as_db_str()))
                    .one(&ctx.db)
                    .await
                    .unwrap()
            },
        )
        .await;
        let recovered = search().await;
        assert_eq!(titles(&recovered), ["alpha ".repeat(64)]);
        for body in [recovered, mcp_search().await] {
            assert_eq!(body["index"]["indexing"], false, "{body}");
            assert_eq!(body["index"]["has_failed_embeddings"], false, "{body}");
        }

        // `omit_data` blanks each hit's body and keeps the hit.
        let omitted = request
            .get("/api/search?query_text=alpha&omit_data=true")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", tenant.workspace_id.to_string())
            .await;
        omitted.assert_status_ok();
        let omitted = omitted.json::<Value>();
        assert_eq!(omitted["hits"].as_array().unwrap().len(), 1, "{omitted}");
        assert_eq!(omitted["hits"][0]["entity"]["data"], Value::Null);

        // A duplicate delivery can fail even though the same document and revision already have a vector.
        reject_long.store(true, Ordering::Relaxed);
        enqueue_for_class(
            &ctx,
            crate::requests::fixtures::shared_sync_args(tenant.workspace_id, entity_id),
        )
        .await
        .unwrap();
        wait_for_failures(2).await;
        let unchanged = search().await;
        assert_eq!(
            unchanged["index"]["has_failed_embeddings"], false,
            "{unchanged}"
        );
        assert_eq!(titles(&unchanged), ["alpha ".repeat(64)]);

        let updated = request
            .put(&format!("/api/entities/{entity_id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"title":"beta ".repeat(64)}}))
            .await;
        updated.assert_status_ok();
        wait_for_failures(3).await;

        crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type":"note","data":{"title":"gamma ".repeat(64)}}),
        )
        .await;
        wait_for_failures(4).await;

        // The harness serves only Shared deliveries; this real queue job stays pending.
        enqueue_for_class(
            &ctx,
            EmbeddingSyncArgs {
                lifecycle_id: None,
                workspace_id: tenant.workspace_id,
                entity_id,
                worker_class: WorkerClass::Official,
            },
        )
        .await
        .unwrap();
        let both = search().await;
        assert_eq!(both["index"]["indexing"], true);
        assert_eq!(both["index"]["has_failed_embeddings"], true);

        request
            .delete(&format!("/api/entities/{entity_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(search().await["index"]["has_failed_embeddings"], true);

        reject_long.store(false, Ordering::Relaxed);
        let reindexed = yorishiro::models::entity_embeddings::reindex_workspace(
            &ctx.db,
            tenant.workspace_id,
            provider.as_ref(),
        )
        .await
        .unwrap();
        assert!(reindexed.failures.is_empty());
        let after_reindex = search().await;
        assert_eq!(after_reindex["index"]["has_failed_embeddings"], false);
        assert_eq!(titles(&after_reindex), ["gamma ".repeat(64)]);
    })
    .await;
}

#[tokio::test]
async fn postgres_search_and_listing_match_equivalent_numeric_filters() {
    if !crate::require_postgres_backend() {
        return;
    }
    let (provider, _server, _) = keyword_provider(768).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        let mut definition = crate::requests::fixtures::note_schema("scores", true);
        definition["entity_types"]["note"]["fields"]["score"] =
            serde_json::json!({"type":"number"});
        crate::requests::fixtures::create_schema(&request, &auth, &definition).await;
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({
                "entity_type": "note",
                "data": {"title":"alpha","score":1}
            }))
            .await;
        created.assert_status(StatusCode::CREATED);
        let record = created.json::<entity_entities::EntityRecord>();
        wait_embedded(&ctx, setup.workspace_id, 1).await;

        let filter = "filter=%7B%22score%22%3A1.0%7D";
        let list = request
            .get(&format!("/api/entities?{filter}"))
            .add_header("Authorization", &auth)
            .await;
        list.assert_status_ok();
        assert_eq!(
            list.json::<Vec<entity_entities::EntityRecord>>()[0].id,
            record.id
        );
        let search = request
            .get(&format!("/api/search?query_text=alpha&{filter}"))
            .add_header("Authorization", &auth)
            .await;
        search.assert_status_ok();
        assert_eq!(titles(&search.json()), ["alpha"]);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one nested schema exercises document indexing, search, and recall"
)]
async fn semantic_search_indexes_only_marked_nested_fields() {
    use sea_orm::PaginatorTrait;
    use serde_json::{Value, json};
    use yorishiro::models::_entities::entity_embeddings::{Column, Entity};

    let (provider, server, inputs) = keyword_provider(768).await;
    let model = provider.model_name();
    boot_with_query_worker_and_drain(
        provider,
        &[
            ("settings.embedding.provider", "openai".into()),
            ("settings.embedding.base_url", server.url.clone().into()),
            ("settings.embedding.model", model.into()),
            ("settings.embedding.dimensions", 768.into()),
        ],
        |request, ctx| async move {
            let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let auth = format!("Bearer {}", setup.api_key);
            let post = async |path: &str, body: Value| {
                let response = request
                    .post(path)
                    .add_header("Authorization", &auth)
                    .json(&body)
                    .await;
                response.assert_status(StatusCode::CREATED);
                response
            };
            let create_note = async |data| {
                post("/api/entities", json!({"entity_type":"note","data":data}))
                    .await
                    .json::<entity_entities::EntityRecord>()
                    .id
            };
            let definition = serde_json::json!({
                "name":"profiles",
                "entity_types":{"note":{"fields":{
                    "title":{"type":"string"},
                    "contacts":{"type":"array","items":{"type":"object","properties":{
                        "label":{"type":"string","x-embed":true},
                        "private":{"type":"string"}
                    }}},
                    "profile":{"type":"object","properties":{
                        "bio":{"type":"string","x-embed":true},
                        "private":{"type":"string"}
                    }}
                }}},
                "relation_types":{"links_to":{"source":"note","target":"note"}}
            });
            post("/api/schemas", definition).await;
            let entity_id = create_note(json!({
                "title":"profile note",
                "contacts":[{"private":"private contact"},{"label":"beta"}],
                "profile":{"bio":"alpha","private":"do not embed"}
            }))
            .await;
            crate::requests::jobs::wait_until(
                "document embedding",
                Duration::from_secs(15),
                || async {
                    (Entity::find_by_id((setup.workspace_id, entity_id))
                        .filter(Column::Embedding.is_not_null())
                        .count(&ctx.db)
                        .await
                        .expect("read embedding")
                        == 1)
                        .then_some(())
                },
            )
            .await;

            let captured = inputs.lock().unwrap().clone();
            assert_eq!(captured.len(), 1, "the nested field produces a document");
            assert!(captured[0].contains("alpha"));
            assert!(captured[0].contains("beta"));
            assert!(!captured[0].contains("do not embed"));
            assert!(!captured[0].contains("private contact"));
            let response = request
                .get("/api/search?query_text=alpha")
                .add_header("Authorization", &auth)
                .await;
            response.assert_status_ok();
            assert_eq!(titles(&response.json()), ["profile note"]);

            let root_id = create_note(json!({"title":"root"})).await;
            post(
                "/api/relations",
                json!({
                    "source_id":root_id,"target_id":entity_id,"relation_type":"links_to"
                }),
            )
            .await;
            let session = super::mcp::initialize(&request, &setup.api_key).await;
            let recalled = super::mcp::call_tool(
                &request,
                &session,
                &setup.api_key,
                "recall_entity_context",
                json!({"entity_id":root_id}),
            )
            .await;
            assert_eq!(
                super::mcp::tool_result_json(&recalled)["relations"][0]["neighbor"]["data"],
                json!({"profile":{"bio":"alpha"},"contacts":[null,{"label":"beta"}]})
            );
        },
        |_| async {},
    )
    .await;
}

#[tokio::test]
async fn semantic_search_returns_indexed_hits_while_document_embeddings_are_pending() {
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let gate = gate.clone();
            async move {
                if body["input"][0].as_str().unwrap().contains("pending note") {
                    let _ = tokio::time::timeout(Duration::from_secs(10), gate.notified()).await;
                }
                let mut vector = vec![0.0_f32; 768];
                vector[0] = 1.0;
                axum::Json(serde_json::json!({"data": [{"index": 0, "embedding": vector}]}))
            }
        }),
    ))
    .await;
    let provider = Arc::new(crate::http_stub::openai_provider(
        &server.url,
        "pending-note",
        768,
    ));
    boot_with_query_worker_and_drain(
        provider.clone(),
        &[
            ("settings.embedding.provider_concurrency", 2.into()),
            ("queue.num_workers", 2.into()),
        ],
        |request, ctx| async move {
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            embedded_notes(&request, &ctx, &tenant, &["indexed note"]).await;
            let authorization = format!("Bearer {}", tenant.api_key);
            crate::requests::fixtures::create_entity(
                &request,
                &authorization,
                &serde_json::json!({
                    "entity_type": "note",
                    "data": {"title": "pending note"},
                }),
            )
            .await;
            let response = request
                .get("/api/search?query_text=note")
                .add_header("Authorization", &authorization)
                .await;
            release.notify_one();
            response.assert_status_ok();
            let response: serde_json::Value = response.json();
            assert_eq!(titles(&response), ["indexed note"]);
            assert_eq!(response["index"]["indexing"], true);
            assert_eq!(response["search"]["requested_mode"], "semantic");
            assert_eq!(response["search"]["effective_mode"], "semantic");
            assert_eq!(response["search"]["degraded"], false);
        },
        |_| async {},
    )
    .await;
}

#[tokio::test]
async fn search_correlates_query_dispatch_and_worker_audit() {
    use yorishiro::models::_entities::api_events::Column;
    use yorishiro::models::api_events::{Entity, Model};

    let (provider, _server, _) = keyword_provider(768).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        embedded_notes(&request, &ctx, &tenant, &["indexed note"]).await;
        let correlation_id = "query-audit-test";
        request
            .get("/api/search?query_text=private-query-text")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .add_header("x-request-id", correlation_id)
            .await
            .assert_status_ok();
        let rows =
            crate::requests::jobs::wait_until("query audit", Duration::from_secs(5), || async {
                let rows = Entity::find()
                    .filter(Column::CorrelationId.eq(correlation_id))
                    .all(&ctx.db)
                    .await
                    .unwrap();
                (rows.len() == 4).then_some(rows)
            })
            .await;
        let find = |name: &str, phase: &str| -> &Model {
            rows.iter()
                .find(|row| row.event_name == name && row.phase == phase)
                .unwrap()
        };
        let search = find("GET /api/search", "completed");
        let dispatch = find("dispatch.publish", "completed");
        let start = find("query_embedding", "started");
        let end = find("query_embedding", "completed");
        assert!(dispatch.job_id.is_some() && search.caller.is_some());
        for row in [dispatch, start, end] {
            assert_eq!(row.job_id, dispatch.job_id);
            assert_eq!(row.invoked_by, search.caller);
            assert_eq!(row.workspace_id, Some(tenant.workspace_id));
        }
        assert_eq!(end.outcome.as_deref(), Some("success"));
        assert!(end.latency_ms.is_some());
        assert!(
            !serde_json::to_string(&rows)
                .unwrap()
                .contains("private-query-text")
        );
    })
    .await;
}

#[tokio::test]
async fn search_needs_one_workspace_and_returns_only_its_results() {
    let (provider, _server, _) = keyword_provider(768).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let first = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            crate::requests::fixtures::create_iam_administrator(&request, &ctx, first.tenant_id)
                .await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, first.tenant_id, administrator).await;
        let response = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"second-search"}}))
            .await;
        response.assert_status(StatusCode::CREATED);
        let second = TestTenant {
            tenant_id: first.tenant_id,
            owner_id: first.owner_id,
            api_key: key.clone(),
            workspace_id: crate::requests::fixtures::uuid(
                &response.json::<serde_json::Value>()["workspace_id"],
            ),
        };
        embedded_notes(&request, &ctx, &first, &["alpha first"]).await;
        embedded_notes(&request, &ctx, &second, &["alpha second"]).await;
        request
            .get("/api/search?query_text=alpha&limit=2")
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let response = request
            .get("/api/search?query_text=alpha&limit=2")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_header("x-workspace-id", second.workspace_id.to_string())
            .await;
        response.assert_status_ok();
        assert_eq!(titles(&response.json()), ["alpha second"]);

        let rows = yorishiro::models::api_events::Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::Phase.eq("completed"))
            .filter(
                yorishiro::models::_entities::api_events::Column::EventName.eq("GET /api/search"),
            )
            .all(&ctx.db)
            .await
            .unwrap();
        let revisions = rows
            .iter()
            .flat_map(|row| row.resources.as_array().cloned().unwrap_or_default())
            .filter(|resource| resource["detail"]["embedding_revision"].is_i64())
            .count();
        assert_eq!(revisions, 1, "one workspace searched: {rows:?}");
        assert!(
            !rows
                .iter()
                .any(|row| row.resources.to_string().contains("alpha"))
        );
    })
    .await;
}

#[tokio::test]
async fn an_unavailable_workspace_does_not_spend_the_search_budget() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    let overrides = [("settings.rate_limit.search_tokens_per_minute", 1.into())];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let first = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root =
            crate::requests::fixtures::issue_tenant_key(&ctx, first.tenant_id, first.owner_id)
                .await;
        let response = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {root}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"unavailable-search"}}))
            .await;
        response.assert_status(StatusCode::CREATED);
        let unavailable: uuid::Uuid =
            serde_json::from_value(response.json::<serde_json::Value>()["workspace_id"].clone())
                .unwrap();
        // Direct write (c): holds the workspace in the reindexing state, which a real reindex leaves as soon as it finishes.
        yorishiro::models::workspace_workspaces::ActiveModel {
            id: Set(unavailable),
            embedding_reindexing: Set(true),
            ..Default::default()
        }
        .update(&ctx.db)
        .await
        .unwrap();
        let response = request
            .get("/api/search?query_text=abc")
            .add_header("Authorization", format!("Bearer {root}"))
            .add_header("x-workspace-id", unavailable.to_string())
            .await;
        response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            response
                .text()
                .contains("workspace embeddings are changing")
        );
        let response = request
            .get("/api/search?query_text=abc")
            .add_header("Authorization", format!("Bearer {root}"))
            .add_header("x-workspace-id", first.workspace_id.to_string())
            .await;
        assert_ne!(response.status_code(), StatusCode::TOO_MANY_REQUESTS);
    })
    .await;
}

/// A note schema without embedded fields, so entities are searchable by keyword only.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures"
)]
async fn keyword_note_schema(request: &loco_rs::TestServer, auth: &str) {
    crate::requests::fixtures::create_schema(request, auth, &serde_json::json!({
            "name": "note",
            "entity_types": { "note": { "fields": { "title": { "type": "string", "required": true } } } }
        })).await;
}

#[tokio::test]
async fn keyword_search_matches_words_without_embeddings() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        keyword_note_schema(&request, &auth).await;
        for title in ["Alpha report", "beta report", "100% done", "100 done"] {
            crate::requests::fixtures::create_entity(
                &request,
                &auth,
                &serde_json::json!({"entity_type": "note", "data": {"title": title}}),
            )
            .await;
        }
        let search = |query: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .get(&format!("/api/search?mode=keyword&query_text={query}"))
                    .add_header("Authorization", auth)
                    .await;
                response.assert_status_ok();
                response.json::<serde_json::Value>()
            }
        };

        let found = search("ALPHA").await;
        assert_eq!(titles(&found), ["Alpha report"], "matching ignores case");
        assert_eq!(found["search"]["requested_mode"], "keyword");
        assert_eq!(found["search"]["effective_mode"], "keyword");
        assert_eq!(found["search"]["degraded"], false);
        assert!(found["hits"][0]["distance"].is_null(), "{found}");

        let mut both = titles(&search("report").await);
        both.sort();
        assert_eq!(both, ["Alpha report", "beta report"]);
        assert_eq!(titles(&search("alpha%20report").await), ["Alpha report"]);
        assert!(
            titles(&search("alpha%20beta").await).is_empty(),
            "every word must match"
        );
        assert_eq!(
            titles(&search("100%25").await),
            ["100% done"],
            "a percent sign is literal, not a wildcard"
        );
        // Words with a backslash, a quote or a non-ASCII letter are matched on the decoded values.
        for (title, query) in [
            ("C:\\temp notes", "C%3A%5Ctemp"),
            ("say \"hello\" now", "%22hello%22"),
            ("\u{c9}cole du soir", "%C3%A9cole"),
        ] {
            crate::requests::fixtures::create_entity(
                &request,
                &auth,
                &serde_json::json!({"entity_type": "note", "data": {"title": title}}),
            )
            .await;
            assert_eq!(titles(&search(query).await), [title], "{query}");
        }
        request
            .get("/api/search?mode=keyword&query_text=a%20b%20c%20d%20e%20f%20g%20h%20i")
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        request
            .get("/api/search?mode=keyword&query_text=%20%20")
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

#[tokio::test]
async fn search_observation_checks_the_control_inside_the_returned_scope() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        keyword_note_schema(&request, &auth).await;
        let record = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type": "note", "data": {"title": "known report"}}),
        )
        .await;
        let id = record["entity_id"].as_str().unwrap();
        let path = format!(
            "/api/search?mode=keyword&query_text=report&entity_type=note&control_entity_id={id}"
        );
        let passed = request.get(&path).add_header("Authorization", &auth).await;
        passed.assert_status_ok();
        let passed = passed.json::<Value>();
        assert_eq!(passed["observation"]["control"]["passed"], true);
        assert_eq!(passed["observation"]["scope"]["entity_type"], "note");
        assert_eq!(passed["observation"]["scope"]["effective_mode"], "keyword");
        assert_eq!(
            passed["observation"]["scope"]["workspace_id"],
            tenant.workspace_id.to_string()
        );
        assert_eq!(
            passed["observation"]["unverified_shapes"],
            json!(["outside_scope", "beyond_returned_hits"])
        );
        assert_eq!(passed["observation"]["outcome"], "hits");
        assert_eq!(passed["observation"]["freshness"], "current");

        let excluded = request
            .get(&format!(
                "{path}&filter=%7B%22title%22%3A%22different%22%7D"
            ))
            .add_header("Authorization", &auth)
            .await;
        excluded.assert_status_ok();
        let excluded = excluded.json::<Value>();
        assert_eq!(excluded["hits"], json!([]));
        assert_eq!(excluded["observation"]["outcome"], "empty");
        assert_eq!(
            excluded["observation"]["scope"]["filter"],
            json!({"title": "different"})
        );
        assert_eq!(excluded["observation"]["control"]["passed"], false);
        assert_eq!(
            excluded["observation"]["next_check"],
            "check_query_type_filters_and_limit"
        );

        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let tool = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "search_entities",
            json!({
                "mode": "keyword",
                "query_text": "report",
                "entity_type": "note",
                "filter": {"title": "different"},
                "control_entity_id": id,
            }),
        )
        .await;
        let tool = super::mcp::tool_result_json(&tool);
        assert_eq!(
            tool["observation"]["control"],
            excluded["observation"]["control"]
        );
        assert_eq!(
            tool["observation"]["scope"],
            excluded["observation"]["scope"]
        );
    })
    .await;
}

#[tokio::test]
async fn auto_search_falls_back_to_keywords_while_embeddings_change() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        keyword_note_schema(&request, &auth).await;
        let record = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &serde_json::json!({"entity_type": "note", "data": {"title": "gamma note"}}),
        )
        .await;
        // Direct write: holds the workspace in the reindexing state, which a real reindex leaves as soon as it finishes.
        yorishiro::models::workspace_workspaces::ActiveModel {
            id: Set(tenant.workspace_id),
            embedding_reindexing: Set(true),
            ..Default::default()
        }
        .update(&ctx.db)
        .await
        .unwrap();

        let id = record["entity_id"].as_str().unwrap();
        let unavailable = request
            .get(&format!(
                "/api/search?query_text=gamma&control_entity_id={id}"
            ))
            .add_header("Authorization", &auth)
            .await;
        unavailable.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        let unavailable = unavailable.json::<serde_json::Value>();
        assert_eq!(unavailable["observation"]["outcome"], "unavailable");
        assert_eq!(unavailable["observation"]["freshness"], "stale");
        assert!(unavailable["observation"]["control"]["passed"].is_null());
        assert!(unavailable["hits"].is_null());

        let fallback = request
            .get("/api/search?mode=auto&query_text=gamma")
            .add_header("Authorization", &auth)
            .await;
        fallback.assert_status_ok();
        let fallback: serde_json::Value = fallback.json();
        assert_eq!(titles(&fallback), ["gamma note"]);
        assert_eq!(fallback["search"]["requested_mode"], "auto");
        assert_eq!(fallback["search"]["effective_mode"], "keyword");
        assert_eq!(fallback["search"]["degraded"], true);
        assert_eq!(fallback["search"]["reason"], "embeddings_changing");
        assert_eq!(
            fallback["observation"]["scope"]["effective_mode"],
            "keyword"
        );
        assert_eq!(
            fallback["observation"]["unverified_shapes"][2],
            "semantic_search"
        );

        let keyword = request
            .get("/api/search?mode=keyword&query_text=gamma")
            .add_header("Authorization", &auth)
            .await;
        keyword.assert_status_ok();
        assert_eq!(
            keyword.json::<serde_json::Value>()["search"]["degraded"],
            false
        );
    })
    .await;
}

/// Opt-in live-provider smoke test using only configured credentials and synthetic documents.
#[tokio::test]
#[ignore = "requires an explicitly configured live OpenAI-compatible embedding endpoint"]
async fn configured_live_provider_embeds_stores_and_searches() {
    use loco_rs::{app::Hooks, environment::Environment};
    use serde::Deserialize;
    use yorishiro::services::embedding::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};

    #[derive(Deserialize)]
    struct LiveSettings {
        embedding: LiveEmbedding,
    }
    #[derive(Deserialize)]
    struct LiveEmbedding {
        provider: String,
        dimensions: usize,
        base_url: String,
        api_key: String,
        model: String,
        send_dimensions_param: bool,
        #[serde(default)]
        query_instruction: String,
        #[serde(default)]
        document_prefix: String,
    }

    let config = App::load_config(&Environment::Test).await.unwrap();
    let settings = config.settings::<LiveSettings>().unwrap().embedding;
    assert_eq!(
        settings.provider, "openai",
        "explicit live provider required"
    );
    assert!(
        !settings.api_key.is_empty(),
        "configured credential required"
    );
    let dimensions = settings.dimensions;
    let provider: Arc<dyn EmbeddingProvider> =
        Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: settings.base_url,
            api_key: settings.api_key,
            model: settings.model,
            dimensions,
            send_dimensions_param: settings.send_dimensions_param,
            query_instruction: settings.query_instruction,
            document_prefix: settings.document_prefix,
        }));
    let vectors = provider
        .embed_batch(&[
            "A cat sleeps on a warm sofa.",
            "PostgreSQL database backup and recovery.",
        ])
        .await
        .unwrap();
    assert_eq!(vectors.len(), 2);
    for vector in &vectors {
        assert_eq!(vector.len(), dimensions);
        assert!(vector.iter().all(|value| value.is_finite()));
        assert!(vector.iter().any(|value| *value != 0.0));
    }
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let documents = [
            "A cat sleeps on a warm sofa.",
            "PostgreSQL database backup and recovery.",
            "Fresh bread is baked in the kitchen.",
        ];
        embedded_notes(&request, &ctx, &setup, &documents).await;
        #[cfg(feature = "enterprise")]
        let session = crate::ee::controllers::mcp::initialize(&request, &setup.api_key).await;
        for (query, expected) in [
            ("A cat sleeps on a warm sofa.", documents[0]),
            ("How do I back up and restore a PostgreSQL database?", documents[1]),
        ] {
            let response = request.get("/api/search")
                .add_query_param("query_text", query)
                .add_query_param("limit", "3")
                .add_header("Authorization", format!("Bearer {}", setup.api_key)).await;
            response.assert_status(StatusCode::OK);
            let hits = response.json::<serde_json::Value>();
            assert_eq!(titles(&hits).len(), 3);
            assert_eq!(titles(&hits)[0], expected, "live semantic ranking");
            assert!(hits["hits"].as_array().unwrap().iter().all(|hit| hit["distance"].as_f64().unwrap().is_finite()));
            #[cfg(feature = "enterprise")]
            {
                let response = crate::controllers::mcp::call_tool(&request, &session, &setup.api_key, "search_entities", serde_json::json!({"query_text":query,"limit":3})).await;
                assert_eq!(response["result"]["isError"], false, "live MCP search failed");
                let mcp_hits = crate::ee::controllers::mcp::tool_result_json(&response);
                assert_eq!(titles(&mcp_hits)[0], expected, "live MCP semantic ranking");
                let ids = |value: &serde_json::Value| value["hits"].as_array().unwrap().iter()
                    .map(|hit| hit["entity"]["entity_id"].clone()).collect::<Vec<_>>();
                assert_eq!(ids(&mcp_hits), ids(&hits), "live transport result IDs");
                assert!(mcp_hits["hits"].as_array().unwrap().iter().all(|hit| hit["distance"].as_f64().unwrap().is_finite()));
            }
        }
        assert_eq!(rows_left(&ctx, setup.workspace_id).await, 0);
        println!("Live embedding smoke passed: dimensions={dimensions}, stored_documents=3, REST queries=2, MCP enabled={}", cfg!(feature = "enterprise"));
    }).await;
}

/// The whole semantic path with the model only in the worker: the server enqueues the query, a worker embeds it as `Query`, and the vector ranks the entities.
/// The two count fields as sent, so a missing field differs from an explicit null.
fn excluded(response: &serde_json::Value) -> [Option<serde_json::Value>; 2] {
    [
        "default_filter_excluded_count",
        "default_filter_excluded_count_exact",
    ]
    .map(|field| response["search"].get(field).cloned())
}

fn counted(count: u64) -> [Option<serde_json::Value>; 2] {
    [Some(count.into()), Some(true.into())]
}

fn not_counted() -> [Option<serde_json::Value>; 2] {
    [Some(serde_json::Value::Null), Some(serde_json::Value::Null)]
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one seeded workspace is searched in every mode and override"
)]
async fn a_default_search_filter_narrows_the_candidates_unless_overridden() {
    let (provider, _server, _inputs) = keyword_provider(768).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &serde_json::json!({
                "name": "note",
                "entity_types": { "note": {
                    "fields": {
                        "title": { "type": "string", "required": true, "x-embed": true },
                        "status": { "type": "string" }
                    },
                    "x-search-default-filter": { "status": "active" }
                } }
            }),
        )
        .await;
        for (title, status) in [
            ("alpha plan", "active"),
            ("beta plan", "archived"),
            ("gamma plan", "active"),
        ] {
            crate::requests::fixtures::create_entity(
                &request,
                &auth,
                &serde_json::json!({
                    "entity_type": "note", "data": { "title": title, "status": status }
                }),
            )
            .await;
        }
        wait_embedded(&ctx, setup.workspace_id, 3).await;

        let search = |extra: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .get(&format!("/api/search?query_text=beta&limit=5{extra}"))
                    .add_header("Authorization", auth)
                    .await;
                response.assert_status_ok();
                response.json::<serde_json::Value>()
            }
        };

        let narrowed = search("&entity_type=note").await;
        assert!(
            !titles(&narrowed).contains(&"beta plan".to_owned()),
            "{narrowed}"
        );
        for kept in ["alpha plan", "gamma plan"] {
            assert!(
                titles(&narrowed).contains(&kept.to_owned()),
                "{kept} stays: {narrowed}"
            );
        }
        assert_eq!(
            narrowed["search"]["default_filter"],
            serde_json::json!({"status": "active"})
        );
        assert_eq!(excluded(&narrowed), counted(1), "{narrowed}");

        let unnarrowed = search("&entity_type=note&default_filter=false").await;
        assert_eq!(titles(&unnarrowed)[0], "beta plan", "{unnarrowed}");
        assert!(
            unnarrowed["search"]["default_filter"].is_null(),
            "{unnarrowed}"
        );
        assert_eq!(excluded(&unnarrowed), not_counted(), "{unnarrowed}");

        let overridden =
            search("&entity_type=note&filter=%7B%22status%22%3A%22archived%22%7D").await;
        assert_eq!(titles(&overridden), ["beta plan"], "{overridden}");
        assert!(
            overridden["search"]["default_filter"].is_null(),
            "{overridden}"
        );
        assert_eq!(excluded(&overridden), not_counted(), "{overridden}");

        let untyped = search("").await;
        assert_eq!(
            titles(&untyped)[0],
            "beta plan",
            "no entity_type means no default filter"
        );

        let keyword = search("&mode=keyword&entity_type=note").await;
        assert!(
            titles(&keyword).is_empty(),
            "the only match is archived: {keyword}"
        );
        assert_eq!(excluded(&keyword), counted(1), "{keyword}");

        let nothing_left_out = request
            .get("/api/search?mode=keyword&entity_type=note&query_text=alpha")
            .add_header("Authorization", &auth)
            .await
            .json::<serde_json::Value>();
        assert_eq!(
            excluded(&nothing_left_out),
            counted(0),
            "{nothing_left_out}"
        );
    })
    .await;
}

#[tokio::test]
async fn search_asks_a_worker_to_embed_the_query_and_ranks_by_the_result() {
    let (provider, _server, inputs) = keyword_provider(768).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        embedded_notes(
            &request,
            &ctx,
            &setup,
            &["alpha plan", "beta plan", "gamma plan"],
        )
        .await;
        let documents = inputs.lock().unwrap().len();
        assert_eq!(documents, 3, "setup embedded three documents");

        let search = |query: &'static str| {
            let request = &request;
            let key = setup.api_key.clone();
            async move {
                request
                    .get(&format!("/api/search?query_text={query}&limit=3"))
                    .add_header("Authorization", format!("Bearer {key}"))
                    .await
            }
        };
        let (beta, alpha) = tokio::join!(search("beta"), search("alpha"));
        for (response, expected) in [(beta, "beta plan"), (alpha, "alpha plan")] {
            assert_eq!(
                response.status_code(),
                StatusCode::OK,
                "{}",
                response.text()
            );
            let hits: serde_json::Value = response.json();
            assert_eq!(titles(&hits)[0], expected, "nearest entity first: {hits}");
            assert!(
                hits["hits"][0]["distance"].as_f64().unwrap() < 1.0e-6,
                "a shared keyword is at distance zero: {hits}"
            );
        }
        let mut queries = inputs.lock().unwrap()[documents..].to_vec();
        queries.sort();
        assert_eq!(
            queries,
            ["alpha", "beta"],
            "each query reaches the HTTP provider once"
        );
        assert_eq!(
            rows_left(&ctx, setup.workspace_id).await,
            0,
            "consumed results are deleted"
        );
    })
    .await;
}

/// With no worker running the search must fail, loudly and boundedly.
#[tokio::test]
async fn search_without_a_worker_times_out_as_service_unavailable_without_a_fallback() {
    let overrides = [("settings.embedding.query_timeout_ms", 300.into())];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let started = std::time::Instant::now();
        let response = request
            .get("/api/search?query_text=alpha")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let waited = started.elapsed();

        assert_eq!(
            response.status_code(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            response.text()
        );
        let body: serde_json::Value = response.json();
        assert_eq!(body["error"]["code"], "provider_busy", "{body}");
        assert!(body["error"]["retry_after_seconds"].as_u64().is_some());
        assert!(
            waited >= Duration::from_millis(300) && waited < Duration::from_secs(10),
            "the wait is bounded by the configured timeout: {waited:?}"
        );
        assert_eq!(
            rows_left(&ctx, setup.workspace_id).await,
            0,
            "the expired request is consumed"
        );
    })
    .await;
}

/// A worker that answers after its request expired must not resurrect it or fail.
#[tokio::test]
async fn a_result_for_an_expired_request_is_discarded() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use yorishiro::models::query_embedding_requests::Entity as Requests;

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (started, gate) = (entered.clone(), release.clone());
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move || {
            let (started, gate) = (started.clone(), gate.clone());
            async move {
                started.notify_one();
                gate.acquire().await.unwrap().forget();
                let mut vector = vec![0.0_f32; 768];
                vector[0] = 1.0;
                axum::Json(serde_json::json!({"data": [{"index": 0, "embedding": vector}]}))
            }
        }),
    ))
    .await;
    let provider = crate::http_stub::openai_provider(&server.url, "late-query-test", 768);
    let (workspace_tx, workspace_rx) = tokio::sync::oneshot::channel();
    boot_with_query_worker_and_drain(
        Arc::new(provider),
        &[],
        |request, ctx| async move {
            let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let search = async {
                request
                    .get("/api/search?query_text=alpha")
                    .add_header("Authorization", format!("Bearer {}", setup.api_key))
                    .await
            };
            let expire = async {
                tokio::time::timeout(Duration::from_secs(10), entered.notified())
                    .await
                    .expect("the real worker reaches the provider before expiry");
                // Observe the HTTP-created request only to synchronize the expiry fault.
                let pending = Requests::find()
                    .filter(query_embedding_requests::Column::WorkspaceId.eq(setup.workspace_id))
                    .one(&ctx.db)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    Requests::expire(&ctx.db, setup.workspace_id, pending.id)
                        .await
                        .unwrap()
                );
            };
            let (response, ()) = tokio::join!(search, expire);
            assert_eq!(response.status_code(), StatusCode::SERVICE_UNAVAILABLE);
            release.add_permits(1);
            workspace_tx.send(setup.workspace_id).unwrap();
        },
        |ctx| async move {
            let workspace_id = workspace_rx.await.unwrap();
            assert_eq!(
                rows_left(&ctx, workspace_id).await,
                0,
                "the late result neither revives nor leaks the request"
            );
        },
    )
    .await;
}

/// A worker that cannot embed records why, and the search reports it as an unavailable service rather than a bad request.
#[tokio::test]
async fn a_worker_failure_reaches_the_caller_as_service_unavailable() {
    let (provider, _server) = unavailable_provider().await;
    boot_with_query_worker(provider, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let response = request
            .get("/api/search?query_text=alpha")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            response.text()
        );
        let body: serde_json::Value = response.json();
        assert_eq!(body["error"]["code"], "backend_unavailable", "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("HTTP 503"),
            "the worker's diagnostic is kept: {body}"
        );
        assert!(!body.to_string().contains("private upstream diagnostic"));
        assert_eq!(rows_left(&ctx, setup.workspace_id).await, 0);
    })
    .await;
}

/// A model whose width the workspace's vectors do not have is refused by the worker, against the same registry the writes use.
#[tokio::test]
async fn a_width_the_workspace_does_not_hold_is_refused_by_the_worker() {
    let (provider, _server, _) = keyword_provider(768).await;
    let (wide_provider, _wide_server, _) = keyword_provider(1024).await;
    boot_with_query_worker(provider, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        embedded_notes(&request, &ctx, &setup, &["alpha plan"]).await;
        ctx.shared_store.insert(wide_provider);

        let response = request
            .get("/api/search?query_text=alpha")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            response.text()
        );
        let message = response.text();
        assert!(
            message.contains("768") && message.contains("1024"),
            "the diagnostic names both widths: {message}"
        );
    })
    .await;
}

#[tokio::test]
async fn removing_the_last_embed_field_removes_the_entity_from_semantic_search() {
    use serde_json::{Value, json};

    let (provider, _server, _) = keyword_provider(768).await;
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({
                "name": "optional-embed",
                "entity_types": {"note": {"fields": {"title": {"type": "string", "x-embed": true}}}}
            }),
        )
        .await;
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({
                "entity_type": "note", "data": {"title": "alpha"}
            }))
            .await;
        created.assert_status(StatusCode::CREATED);
        let record = created.json::<entity_entities::EntityRecord>();
        wait_embedded(&ctx, tenant.workspace_id, 1).await;
        let search_path = "/api/search?query_text=alpha";
        let before = request
            .get(search_path)
            .add_header("Authorization", &auth)
            .await;
        before.assert_status_ok();
        assert_eq!(titles(&before.json()), ["alpha"]);
        request
            .put(&format!("/api/entities/{}", record.id))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {}}))
            .await
            .assert_status_ok();
        let after = crate::requests::jobs::wait_until(
            "embedding sync to finish",
            Duration::from_secs(15),
            || async {
                let res = request
                    .get(search_path)
                    .add_header("Authorization", &auth)
                    .await;
                if res.status_code() == StatusCode::SERVICE_UNAVAILABLE
                    && res
                        .text()
                        .contains("workspace embeddings are changing; retry semantic search")
                {
                    return None;
                }
                res.assert_status_ok();
                let body = res.json::<Value>();
                (body["index"]["indexing"] == false).then_some(body)
            },
        )
        .await;
        assert_eq!(after["hits"], json!([]));
        request
            .put(&format!("/api/entities/{}", record.id))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "restored alpha"}}))
            .await
            .assert_status_ok();
        crate::requests::jobs::wait_until(
            "restored embedding",
            Duration::from_secs(15),
            || async {
                let res = request
                    .get(search_path)
                    .add_header("Authorization", &auth)
                    .await;
                if res.status_code() == StatusCode::SERVICE_UNAVAILABLE
                    && res
                        .text()
                        .contains("workspace embeddings are changing; retry semantic search")
                {
                    return None;
                }
                res.assert_status_ok();
                (titles(&res.json()) == ["restored alpha"]).then_some(())
            },
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn search_rejects_a_different_model_of_the_same_width() {
    let (query_provider, server, _) = keyword_provider(768).await;
    let document_provider =
        crate::http_stub::openai_provider(&server.url, "previous-document-model", 768);
    let document_provider = Arc::new(document_provider) as Arc<dyn EmbeddingProvider>;
    boot_with_query_worker(document_provider, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        embedded_notes(&request, &ctx, &setup, &["alpha plan"]).await;
        let path = "/api/search?query_text=alpha";
        let auth = format!("Bearer {}", setup.api_key);
        let before = request.get(path).add_header("Authorization", &auth).await;
        before.assert_status_ok();
        assert_eq!(titles(&before.json()), ["alpha plan"]);
        ctx.shared_store.insert(query_provider);
        let mismatch = request.get(path).add_header("Authorization", &auth).await;
        mismatch.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            mismatch
                .text()
                .contains("workspace embeddings are changing; retry semantic search")
        );
        // The workspace owner asks for the reindex; the real worker re-embeds with the current model.
        request
            .post("/api/migration-jobs/reindex")
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::ACCEPTED);
        crate::requests::jobs::wait_until(
            "the reindex to publish",
            Duration::from_secs(15),
            || async {
                let response = request.get(path).add_header("Authorization", &auth).await;
                (response.status_code() == StatusCode::OK).then_some(())
            },
        )
        .await;
        let after = request.get(path).add_header("Authorization", &auth).await;
        after.assert_status_ok();
        assert_eq!(titles(&after.json()), ["alpha plan"]);
    })
    .await;
}

fn is_generation_change(status: StatusCode, body: &str) -> bool {
    status == StatusCode::SERVICE_UNAVAILABLE
        && body.contains("workspace embeddings are changing; retry semantic search")
}

#[tokio::test]
async fn a_stale_no_text_worker_preserves_the_restored_search_hit() {
    use loco_rs::bgworker::BackgroundWorker;
    use serde_json::{Value, json};
    use yorishiro::workers::embedding_sync::EmbeddingSyncWorker;

    let (provider, _server, _) = keyword_provider(768).await;
    boot_with_query_worker_and_drain(
        provider,
        &[("settings.embedding.provider_concurrency", 2.into())],
        |request, ctx| async move {
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let auth = format!("Bearer {}", tenant.api_key);
            crate::requests::fixtures::create_schema(
                &request,
                &auth,
                &json!({
                    "name": "optional-embed", "entity_types": {"note": {"fields": {
                        "title": {"type": "string", "x-embed": true}
                    }}}
                }),
            )
            .await;
            let created = request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type": "note", "data": {}}))
                .await;
            created.assert_status(StatusCode::CREATED);
            let entity_id = created.json::<entity_entities::EntityRecord>().id;

            // Pause only this delivery after SQL has returned the old snapshot.
            let (read, snapshot_read) = tokio::sync::oneshot::channel();
            let read = std::sync::Mutex::new(Some(read));
            let (resume, released) = std::sync::mpsc::channel();
            let released = std::sync::Mutex::new(released);
            let mut stale_ctx = ctx.clone();
            stale_ctx.db.set_metric_callback(move |metric| {
                let sql = &metric.statement.sql;
                if !metric.failed
                    && sql.starts_with("SELECT")
                    && sql.contains("FROM \"entity_entities\"")
                    && let Some(read) = read.lock().unwrap().take()
                    && read.send(()).is_ok()
                {
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30))
                        .unwrap();
                }
            });
            let args = crate::requests::fixtures::shared_sync_args(tenant.workspace_id, entity_id);
            let runtime = tokio::runtime::Handle::current();
            let stale = tokio::task::spawn_blocking(move || {
                runtime.block_on(EmbeddingSyncWorker::build(&stale_ctx).perform(args))
            });
            tokio::time::timeout(Duration::from_secs(10), snapshot_read)
                .await
                .expect("stale worker read the no-text entity")
                .unwrap();
            request
                .put(&format!("/api/entities/{entity_id}"))
                .add_header("Authorization", &auth)
                .json(&json!({"data": {"title": "restored alpha"}}))
                .await
                .assert_status_ok();
            let search = || {
                request
                    .get("/api/search?query_text=alpha")
                    .add_header("Authorization", &auth)
            };
            crate::requests::jobs::wait_until(
                "restored vector to be published",
                Duration::from_secs(15),
                || async {
                    let res = search().await;
                    if is_generation_change(res.status_code(), &res.text()) {
                        return None;
                    }
                    res.assert_status_ok();
                    let body = res.json::<Value>();
                    (body["index"]["indexing"] == false && titles(&body) == ["restored alpha"])
                        .then_some(())
                },
            )
            .await;

            resume.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), stale)
                .await
                .expect("stale worker finished")
                .unwrap()
                .unwrap();
            let res = search().await;
            res.assert_status_ok();
            assert_eq!(titles(&res.json()), ["restored alpha"]);
        },
        |_| async {},
    )
    .await;
}

#[tokio::test]
async fn scheduled_reindex_repairs_a_failed_no_text_embedding_delete() {
    use loco_rs::task::{Task, Vars};
    use sea_orm::{ConnectionTrait, DbBackend};
    use serde_json::{Value, json};

    use crate::requests::jobs::wait_until;

    let (provider, server, _) = keyword_provider(768).await;
    let model = provider.model_name();
    boot_with_query_worker_and_drain(
        provider,
        &[
            ("settings.embedding.provider", "openai".into()),
            ("settings.embedding.base_url", server.url.clone().into()),
            ("settings.embedding.model", model.into()),
            ("settings.embedding.dimensions", 768.into()),
        ],
        |request, ctx| async move {
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let auth = format!("Bearer {}", tenant.api_key);
            crate::requests::fixtures::create_schema(
                &request,
                &auth,
                &json!({"name": "note", "entity_types": {"note": {"fields": {
                    "title": {"type": "string", "x-embed": true}
                }}}}),
            )
            .await;
            let created = request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type": "note", "data": {"title": "alpha"}}))
                .await;
            created.assert_status(StatusCode::CREATED);
            let entity_id = created.json::<entity_entities::EntityRecord>().id;
            let search = || async {
                request
                    .get("/api/search?query_text=alpha")
                    .add_header("Authorization", &auth)
                    .await
            };
            wait_until("initial vector", Duration::from_secs(15), || async {
                let response = search().await;
                if is_generation_change(response.status_code(), &response.text()) {
                    return None;
                }
                response.assert_status_ok();
                (titles(&response.json()) == ["alpha"]).then_some(())
            })
            .await;
            let (install, remove) = match ctx.db.get_database_backend() {
                DbBackend::Sqlite => (
                    "CREATE TRIGGER fail_vector_delete BEFORE DELETE ON entity_embeddings \
                     BEGIN SELECT RAISE(ABORT, 'injected vector delete failure'); END",
                    "DROP TRIGGER fail_vector_delete",
                ),
                DbBackend::Postgres => (
                    "CREATE FUNCTION fail_vector_delete() RETURNS trigger LANGUAGE plpgsql AS $$ \
                     BEGIN RAISE EXCEPTION 'injected vector delete failure'; END; $$; \
                     CREATE TRIGGER fail_vector_delete BEFORE DELETE ON entity_embeddings \
                     FOR EACH ROW EXECUTE FUNCTION fail_vector_delete()",
                    "DROP TRIGGER fail_vector_delete ON entity_embeddings",
                ),
                backend => panic!("unexpected test backend: {backend:?}"),
            };
            ctx.db.execute_unprepared(install).await.unwrap();
            request
                .put(&format!("/api/entities/{entity_id}"))
                .add_header("Authorization", &auth)
                .json(&json!({"data": {}}))
                .await
                .assert_status_ok();
            wait_until(
                "failed deletion to gate search",
                Duration::from_secs(15),
                || async {
                    let response = search().await;
                    is_generation_change(response.status_code(), &response.text()).then_some(())
                },
            )
            .await;
            ctx.db.execute_unprepared(remove).await.unwrap();
            yorishiro::tasks::reindex_scheduler::ReindexScheduler
                .run(&ctx, &Vars::default())
                .await
                .unwrap();
            let repaired = wait_until("repaired index", Duration::from_secs(15), || async {
                let response = search().await;
                if is_generation_change(response.status_code(), &response.text()) {
                    return None;
                }
                response.assert_status_ok();
                Some(response.json::<Value>())
            })
            .await;
            assert_eq!(repaired["hits"], json!([]));
        },
        |_| async {},
    )
    .await;
}

/// `YORISHIRO_EMBEDDING_PROVIDER=none` on the worker is an accurate, immediate answer, not a timeout.
#[tokio::test]
async fn a_disabled_embedding_provider_is_reported_by_the_worker() {
    let settings: yorishiro::data::settings::Settings = serde_json::from_value(serde_json::json!({
        "max_tenants": 1,
        "embedding": {
            "provider": "none", "dimensions": 768, "base_url": null, "api_key": "",
            "model": null, "send_dimensions_param": false,
            "local_model": "multilingual-e5-base", "local_max_sequence_length": 512
        },
        "rate_limit": {
            "auth_max_requests": 10, "auth_window_seconds": 60, "search_tokens_per_minute": 100_000
        },
        "db_load_guard": { "threshold": 0, "sustain_seconds": 30, "poll_seconds": 5 }
    }))
    .expect("settings");
    let settings_provider = yorishiro::services::embedding::build_embedding_provider(&settings)
        .await
        .expect("provider");
    boot_with_query_worker(settings_provider, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let response = request
            .get("/api/search?query_text=alpha")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            response.text()
        );
        assert!(
            response
                .text()
                .contains("no embedding provider is configured")
        );
    })
    .await;
}

/// The auth check (`Verified`) runs before the query is queued: no key at all must be rejected with 401, not 503.
#[tokio::test]
async fn search_requires_authentication() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        let response = request.get("/api/search?query_text=hello").await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn search_results_include_entity_provenance_over_rest_and_mcp() {
    use serde_json::json;

    let provenance = json!({
        "origin_kind": "researched",
        "authority": "unverified",
        "permitted_use": "open_only",
        "usable_scope": "internal review",
        "invalidating_events": ["source superseded"],
        "unverified_scopes": [{
            "scope": "external sources",
            "reason": "not checked"
        }]
    });
    let (provider, _server, _) = keyword_provider(768).await;
    boot_with_query_worker(provider, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &crate::requests::fixtures::note_schema("provenance-search", true),
        )
        .await;
        crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({
                "entity_type": "note",
                "data": {"title": "alpha provenance"},
                "provenance": provenance
            }),
        )
        .await;
        wait_embedded(&ctx, setup.workspace_id, 1).await;

        let response = request
            .get("/api/search?query_text=alpha")
            .add_header("Authorization", &auth)
            .await;
        response.assert_status_ok();
        let body = response.json::<serde_json::Value>();
        assert_eq!(body["hits"][0]["entity"]["provenance"], provenance);
        let session = super::mcp::initialize(&request, &setup.api_key).await;
        let mcp = super::mcp::call_tool(
            &request,
            &session,
            &setup.api_key,
            "search_entities",
            json!({"query_text": "alpha"}),
        )
        .await;
        let mcp = super::mcp::tool_result_json(&mcp);
        assert_eq!(mcp["hits"][0]["entity"]["provenance"], provenance);
        assert_eq!(mcp["hits"], body["hits"]);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one rejected document is found, explained and retried over REST and MCP"
)]
async fn a_failed_document_embedding_can_be_listed_explained_and_retried() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::{Json, Router, response::IntoResponse, routing::post};
    use serde_json::{Value, json};

    let reject_long = Arc::new(AtomicBool::new(true));
    let reject = reject_long.clone();
    let server = crate::http_stub::HttpStub::start(Router::new().route(
        "/embeddings",
        post(move |Json(body): Json<Value>| {
            let reject = reject.load(Ordering::Relaxed);
            async move {
                let inputs = body["input"].as_array().expect("embedding inputs");
                if reject && inputs.iter().any(|text| text.as_str().unwrap().len() > 64) {
                    return (
                        StatusCode::BAD_REQUEST,
                        "request (82627 tokens) exceeds the available context size (32768 tokens)",
                    )
                        .into_response();
                }
                crate::http_stub::embeddings(&body, |_| vec![1.0; 768]).into_response()
            }
        }),
    ))
    .await;
    let provider = Arc::new(crate::http_stub::openai_provider(
        &server.url,
        "limited-input",
        768,
    ));
    boot_with_query_worker(provider.clone(), |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let workspace = tenant.workspace_id.to_string();
        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let get = async |path: &str| {
            let response = request
                .get(path)
                .add_header("Authorization", &auth)
                .add_header("x-workspace-id", &workspace)
                .await;
            response.assert_status_ok();
            response.json::<Value>()
        };
        let retry = async |body: Value| {
            let response = request
                .post("/api/entities/embedding-failures/retry")
                .add_header("Authorization", &auth)
                .add_header("x-workspace-id", &workspace)
                .json(&body)
                .await;
            response.assert_status(StatusCode::ACCEPTED);
            response.json::<Value>()
        };

        // Checked before the entity exists: the queue worker is already running and may record the failure at once.
        assert_eq!(get("/api/entities/embedding-failures").await["total"], 0);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &crate::requests::fixtures::note_schema("bounded-input", true),
        )
        .await;
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"title":"alpha ".repeat(64)}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let entity_id = created.json::<entity_entities::EntityRecord>().id;

        crate::requests::jobs::wait_until(
            "the failure to be recorded",
            Duration::from_secs(15),
            || async {
                (get("/api/entities/embedding-failures").await["total"] == 1).then_some(())
            },
        )
        .await;

        // The failure is found without the server log, with its reason, guidance and no content.
        let listed = get("/api/entities/embedding-failures").await;
        let failure = &listed["failures"][0];
        assert_eq!(failure["entity_id"], entity_id.to_string(), "{listed}");
        assert_eq!(failure["entity_type"], "note");
        assert_eq!(failure["error"], "context_length_exceeded", "{listed}");
        assert_eq!(failure["retryable"], false);
        assert!(failure["failed_at"].is_string(), "{listed}");
        assert!(
            failure["description"].as_str().unwrap().contains("longer"),
            "{listed}"
        );
        assert!(
            !listed.to_string().contains("alpha"),
            "the entity content stays out of the listing: {listed}"
        );

        // The count is visible where a user already looks.
        assert_eq!(
            get(&format!("/api/workspaces/{}", tenant.workspace_id)).await["failed_embeddings"],
            1
        );
        let searched = get("/api/search?query_text=alpha").await;
        assert_eq!(searched["index"]["failed_embeddings"], 1, "{searched}");
        assert_eq!(searched["index"]["has_failed_embeddings"], true);

        // The same listing is a tool for MCP clients.
        let response = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_failed_embeddings",
            json!({}),
        )
        .await;
        assert_eq!(super::mcp::tool_result_json(&response), listed);

        // A failure that fails the same way again is not queued unless the caller asks.
        let skipped = retry(json!({})).await;
        assert_eq!(skipped, json!({"queued": 0, "skipped_permanent": 1}));
        assert_eq!(get("/api/entities/embedding-failures").await["total"], 1);

        reject_long.store(false, Ordering::Relaxed);
        let queued = retry(json!({"include_permanent": true})).await;
        assert_eq!(queued, json!({"queued": 1, "skipped_permanent": 0}));
        crate::requests::jobs::wait_until(
            "the retried embedding to succeed",
            Duration::from_secs(15),
            || async {
                (get("/api/entities/embedding-failures").await["total"] == 0).then_some(())
            },
        )
        .await;
        assert_eq!(
            get(&format!("/api/workspaces/{}", tenant.workspace_id)).await["failed_embeddings"],
            0
        );
        let recovered = get("/api/search?query_text=alpha").await;
        assert_eq!(recovered["index"]["failed_embeddings"], 0, "{recovered}");
        assert_eq!(titles(&recovered), ["alpha ".repeat(64)]);
    })
    .await;
}
