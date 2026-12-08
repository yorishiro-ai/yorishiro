use crate::requests::boot_request;
use crate::requests::boot_request_with;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use axum::http::StatusCode;
use sea_orm::{ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, PaginatorTrait, QueryFilter};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::models::inference_jobs::{self, InferenceJobStatus};
use yorishiro::models::_entities::inference_jobs as rows;

/// Setting, reading and clearing a workspace's LLM credentials over REST.
#[tokio::test]
async fn llm_key_set_get_and_clear_round_trip() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let provider = crate::http_stub::llm_provider().await;

        let missing = request
            .get("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            missing.status_code(),
            StatusCode::NOT_FOUND,
            "response: {:?}",
            missing.text()
        );

        let put = request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": format!("{}/", provider.url),
                "model": "gpt-4o-mini",
                "api_key": "sk-secret-value"
            }))
            .await;
        assert_eq!(
            put.status_code(),
            StatusCode::NO_CONTENT,
            "response: {:?}",
            put.text()
        );

        let get = request
            .get("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            get.status_code(),
            StatusCode::OK,
            "response: {:?}",
            get.text()
        );
        let body: serde_json::Value = get.json();
        assert_eq!(body["base_url"], provider.url);
        assert_eq!(body["model"], "gpt-4o-mini");
        assert_eq!(body["configured"], true);
        let rendered = get.text();
        assert!(
            !rendered.contains("sk-secret-value"),
            "the key must never be returned: {rendered}"
        );

        let delete = request
            .delete("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            delete.status_code(),
            StatusCode::NO_CONTENT,
            "response: {:?}",
            delete.text()
        );

        let after_delete = request
            .get("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(after_delete.status_code(), StatusCode::NOT_FOUND);
    })
    .await;
}

/// A scheme that could never be a chat-completions endpoint is refused before anything is stored, and a URL with no scheme at all is refused too rather than becoming a relative path.
#[tokio::test]
async fn a_non_http_base_url_is_refused() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        for bad_url in [
            "file:///etc/passwd",
            "gopher://example.com",
            "api.example.com/v1",
        ] {
            let put = request
                .put("/api/workspace/llm-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({
                    "base_url": bad_url,
                    "model": "m",
                    "api_key": "k"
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

/// A provider URL that names a private, loopback or link-local address is refused unless an operator allowed its network.
#[tokio::test]
async fn a_private_base_url_is_refused_unless_its_network_is_allowed() {
    let overrides = [("settings.provider_allowed_networks", serde_json::json!([]))];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        for (path, body) in [
            (
                "/api/workspace/llm-provider",
                serde_json::json!({"model": "m", "api_key": "k"}),
            ),
            (
                "/api/workspace/embedding-provider",
                serde_json::json!({"model": "m", "api_key": "k", "dimensions": 8}),
            ),
        ] {
            for url in [
                "http://169.254.169.254/latest",
                "http://127.0.0.1:9/v1",
                "http://[::1]/v1",
                "http://10.0.0.5/v1",
            ] {
                let mut body = body.clone();
                body["base_url"] = url.into();
                let put = request
                    .put(path)
                    .add_header("Authorization", format!("Bearer {}", setup.api_key))
                    .json(&body)
                    .await;
                assert_eq!(put.status_code(), 422, "{path} {url}: {}", put.text());
                assert!(
                    put.text().contains("public address"),
                    "{path} {url}: {}",
                    put.text()
                );
            }
        }
    })
    .await;
}

/// A host name is resolved when the provider is called, and a name that points at a private address is refused.
#[tokio::test]
async fn a_host_name_that_resolves_to_a_private_address_is_refused_until_its_network_is_allowed() {
    for (allowed, expected) in [
        (serde_json::json!([]), false),
        (serde_json::json!(["127.0.0.0/8", "::1/128"]), true),
    ] {
        let overrides = [("settings.provider_allowed_networks", allowed)];
        boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
            let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let provider = crate::http_stub::llm_provider().await;
            let by_name = provider.url.replace("127.0.0.1", "localhost");
            let put = request
                .put("/api/workspace/llm-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({"base_url": by_name, "model": "m", "api_key": "k"}))
                .await;
            assert_eq!(
                put.status_code() == StatusCode::NO_CONTENT,
                expected,
                "{by_name}: {} {}",
                put.status_code(),
                put.text()
            );
        })
        .await;
    }
}

/// A workspace with no credentials configured is refused with one clear error before any entity is scanned, rather than reporting zero applied in a way that reads as "nothing to infer".
#[tokio::test]
async fn infer_fill_without_a_configured_key_is_refused() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let create_schema = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "name": "note",
                "entity_types": {
                    "note": { "fields": { "title": { "type": "string", "required": true } } }
                }
            }))
            .await;
        assert_eq!(
            create_schema.status_code(),
            201,
            "response: {:?}",
            create_schema.text()
        );

        let infer = request
            .post("/api/schemas/active/note/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            infer.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "response: {:?}",
            infer.text()
        );
        let session = crate::controllers::mcp::initialize(&request).await;
        let mcp = crate::controllers::mcp::mcp_call(
            &request,
            &session,
            &setup.api_key,
            2,
            "tools/call",
            serde_json::json!({"name":"create_inference_job","arguments":{"schema_name":"note"}}),
        )
        .await;
        assert_eq!(mcp["result"]["isError"], true);
        assert_eq!(
            mcp["result"]["structuredContent"],
            infer.json::<serde_json::Value>()
        );
        assert!(
            mcp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("no LLM credentials configured")
        );
    })
    .await;
}

/// An unlicensed deployment answers the same 404 whether or not a valid key is presented, so an anonymous prober cannot tell "does not exist" from "exists but locked".
#[tokio::test]
async fn an_unlicensed_deployment_answers_the_same_without_a_valid_key() {
    let overrides = [crate::requests::unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let with_key = request
            .post("/api/schemas/active/note/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let without_key = request.post("/api/schemas/active/note/infer-fill").await;

        assert_eq!(with_key.status_code(), without_key.status_code());
        assert_eq!(with_key.status_code(), StatusCode::NOT_FOUND);
    })
    .await;
}

/// A proposal remains separate from the entity until an explicit confirmation.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one pending proposal remains unchanged through queued authorization failures before explicit MCP confirmation and snapshot-backed undo"
)]
async fn proposals_require_explicit_confirmation_and_undo_reverses_it() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let entity = create_inference_candidate(&request, &setup).await;

        let job_id = create_completed_proposal(&request, &ctx, &setup, "a stub summary".into()).await;

        let get_entity = request
            .get(&format!("/api/entities/{entity}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            get_entity.status_code(),
            200,
            "response: {:?}",
            get_entity.text()
        );
        let fetched: serde_json::Value = get_entity.json();
        assert!(
            fetched["data"].get("summary").is_none(),
            "the proposal must not be written before confirmation: {fetched:?}"
        );

        let iam_key = crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id).await;
        let member = crate::requests::fixtures::create_member(&request, &ctx, setup.tenant_id, "confirm-iam").await;
        let key = crate::requests::fixtures::create_key(&ctx.db, setup.workspace_id, Some(member.id)).await.unwrap();
        let document = serde_json::json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["inference:ConfirmInferenceProposals"],
            "Resource":[format!("yrn:workspace:{}:{}", setup.tenant_id, setup.workspace_id)]}]});
        for deny in [false, true] {
            let policy = request.post("/api/policies")
                .add_header("Authorization", format!("Bearer {iam_key}"))
                .json(&serde_json::json!({"name":format!("confirm-{deny}"),"document":document})).await;
            policy.assert_status(StatusCode::CREATED);
            let policy_id = policy.json::<serde_json::Value>()["policy_id"].as_str().unwrap().to_owned();
            let attachment = format!("/api/users/{}/policies/{policy_id}", member.id);
            request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                .await.assert_status(StatusCode::NO_CONTENT);
            let queued = request.post(&format!("/api/inference-jobs/{job_id}/confirm"))
                .add_header("Authorization", format!("Bearer {}", key.plaintext)).await;
            queued.assert_status(StatusCode::ACCEPTED);
            let id = queued.json::<serde_json::Value>()["confirmation_job_id"].as_str().unwrap().parse().unwrap();
            if deny {
                let mut denied = document.clone();
                denied["Statement"][0]["Effect"] = serde_json::json!("Deny");
                crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &denied).await;
            } else {
                request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
            crate::requests::jobs::fail_via_api(&request, &ctx, id, &setup.api_key,
                &format!("/api/inference-jobs/confirmations/{id}")).await;
            let unchanged = request.get(&format!("/api/entities/{entity}"))
                .add_header("Authorization", format!("Bearer {}", setup.api_key)).await;
            unchanged.assert_status_ok();
            assert_eq!(unchanged.json::<serde_json::Value>()["data"], fetched["data"]);
        }
        let revoked = crate::requests::fixtures::create_key(
            &ctx.db,
            setup.workspace_id,
            Some(setup.owner_id),
        )
        .await
        .expect("issue confirmation automation key");
        let denied = request
            .post(&format!("/api/inference-jobs/{job_id}/confirm"))
            .add_header("Authorization", format!("Bearer {}", revoked.plaintext))
            .await;
        assert_eq!(
            denied.status_code(),
            StatusCode::ACCEPTED,
            "{}",
            denied.text()
        );
        let denied_id = denied.json::<serde_json::Value>()["confirmation_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        crate::requests::fixtures::revoke_key(&ctx, revoked.id).await;
        crate::requests::jobs::fail_via_api(
            &request,
            &ctx,
            denied_id,
            &setup.api_key,
            &format!("/api/inference-jobs/confirmations/{denied_id}"),
        )
        .await;
        let unchanged = request
            .get(&format!("/api/entities/{entity}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(unchanged.status_code(), StatusCode::OK);
        assert_eq!(
            unchanged.json::<serde_json::Value>()["data"],
            fetched["data"]
        );

        let session = crate::controllers::mcp::initialize(&request).await;
        let confirm = crate::controllers::mcp::mcp_call(&request, &session, &setup.api_key, 40, "tools/call",
            serde_json::json!({"name":"confirm_inference_proposals","arguments":{"inference_job_id":job_id}})).await;
        let accepted = crate::controllers::mcp::tool_result_json(&confirm);
        let confirmation_id = accepted["confirmation_job_id"].as_str().unwrap().parse().unwrap();
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            confirmation_id,
            &setup.api_key,
            &format!("/api/inference-jobs/confirmations/{confirmation_id}"),
        )
        .await;
        let status = request
            .get(&format!(
                "/api/inference-jobs/confirmations/{confirmation_id}"
            ))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(status.status_code(), StatusCode::OK, "{}", status.text());
        assert_eq!(status.json::<serde_json::Value>()["result"]["confirmed"], 1);

        let undo = request
            .post(&format!("/api/migration-jobs/{job_id}:undo"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            undo.status_code(),
            StatusCode::ACCEPTED,
            "response: {:?}",
            undo.text()
        );
        let undo_report: serde_json::Value = undo.json();
        let undo_id = undo_report["migration_job_id"].as_str().unwrap().parse().unwrap();
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            undo_id,
            &setup.api_key,
            &format!("/api/migration-jobs/{undo_id}"),
        )
        .await;

        let get_after_undo = request
            .get(&format!("/api/entities/{entity}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let fetched_after_undo: serde_json::Value = get_after_undo.json();
        assert!(
            fetched_after_undo["data"].get("summary").is_none(),
            "undo must restore the pre-inference state: {fetched_after_undo:?}"
        );
    })
    .await;
}

/// An undo must not overwrite what a person wrote after the confirmation.
#[tokio::test]
async fn undo_keeps_an_edit_made_after_the_confirmation() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let entity = create_inference_candidate(&request, &setup).await;
        let job_id =
            create_completed_proposal(&request, &ctx, &setup, "a stub summary".into()).await;
        let auth = format!("Bearer {}", setup.api_key);

        let queued = request
            .post(&format!("/api/inference-jobs/{job_id}/confirm"))
            .add_header("Authorization", &auth)
            .await;
        queued.assert_status(StatusCode::ACCEPTED);
        let confirmation_id = queued.json::<serde_json::Value>()["confirmation_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            confirmation_id,
            &setup.api_key,
            &format!("/api/inference-jobs/confirmations/{confirmation_id}"),
        )
        .await;

        request
            .put(&format!("/api/entities/{entity}"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"data":{"title":"original","summary":"written by a person"}}))
            .await
            .assert_status_ok();

        let undo = request
            .post(&format!("/api/migration-jobs/{job_id}:undo"))
            .add_header("Authorization", &auth)
            .await;
        undo.assert_status(StatusCode::ACCEPTED);
        let undo_id = undo.json::<serde_json::Value>()["migration_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            undo_id,
            &setup.api_key,
            &format!("/api/migration-jobs/{undo_id}"),
        )
        .await;

        let status = request
            .get(&format!("/api/migration-jobs/{undo_id}"))
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(
            status.json::<serde_json::Value>()["result"]["changed_since_job"],
            1
        );
        let after = request
            .get(&format!("/api/entities/{entity}"))
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(
            after.json::<serde_json::Value>()["data"]["summary"],
            "written by a person"
        );
    })
    .await;
}

/// Invalid proposals are marked invalid and do not leave a snapshot behind.
#[tokio::test]
async fn invalid_proposals_do_not_leave_a_snapshot() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let entity = create_inference_candidate(&request, &setup).await;
        let job_id = create_completed_proposal(&request, &ctx, &setup, 12345.into()).await;
        let auth = format!("Bearer {}", setup.api_key);
        let accepted = request
            .post(&format!("/api/inference-jobs/{job_id}/confirm"))
            .add_header("Authorization", &auth)
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id: Uuid = accepted.json::<serde_json::Value>()["confirmation_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let path = format!("/api/inference-jobs/confirmations/{id}");
        crate::requests::jobs::finish_via_api(&request, &ctx, id, &setup.api_key, &path).await;
        let report = request.get(&path).add_header("Authorization", &auth).await;
        report.assert_status_ok();
        assert_eq!(report.json::<serde_json::Value>()["result"]["invalid"], 1);

        let fetched = request
            .get(&format!("/api/entities/{entity}"))
            .add_header("Authorization", &auth)
            .await;
        fetched.assert_status_ok();
        assert!(
            fetched.json::<serde_json::Value>()["data"]
                .get("summary")
                .is_none()
        );

        let remaining = yorishiro::models::_entities::entity_snapshots::Entity::find()
            .filter(
                yorishiro::models::_entities::entity_snapshots::Column::WorkspaceId
                    .eq(setup.workspace_id),
            )
            .filter(yorishiro::models::_entities::entity_snapshots::Column::JobId.eq(job_id))
            .count(&ctx.db)
            .await
            .expect("count snapshots");
        assert_eq!(remaining, 0, "a rejected write must not leave a snapshot");
    })
    .await;
}

#[expect(
    clippy::future_not_send,
    reason = "the test server uses thread-local HTTP futures"
)]
async fn create_inference_candidate(request: &loco_rs::TestServer, setup: &TestTenant) -> Uuid {
    use serde_json::{Value, json};

    let auth = format!("Bearer {}", setup.api_key);
    let mut schema = crate::requests::fixtures::note_schema("note", false);
    request
        .post("/api/schemas")
        .add_header("Authorization", &auth)
        .json(&schema)
        .await
        .assert_status(StatusCode::CREATED);
    let entity = request
        .post("/api/entities")
        .add_header("Authorization", &auth)
        .json(&json!({"schema_name":"note","entity_type":"note","data":{"title":"original"}}))
        .await;
    entity.assert_status(StatusCode::CREATED);
    schema["entity_types"]["note"]["fields"]["summary"] = json!({"type":"string"});
    request
        .post("/api/schemas")
        .add_header("Authorization", &auth)
        .json(&schema)
        .await
        .assert_status(StatusCode::CREATED);
    entity.json::<Value>()["entity_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[expect(
    clippy::future_not_send,
    reason = "the test server uses thread-local HTTP futures"
)]
async fn create_completed_proposal(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
    setup: &TestTenant,
    summary: serde_json::Value,
) -> Uuid {
    let provider =
        crate::http_stub::llm_provider_returning(serde_json::json!({"summary":summary})).await;
    let (job_id, lifecycle_id) = enqueue_inference(request, ctx, setup, &provider.url).await;
    let path = format!("/api/inference-jobs/{job_id}");
    crate::requests::jobs::finish_via_api(request, ctx, lifecycle_id, &setup.api_key, &path).await;
    job_id
}

#[expect(
    clippy::future_not_send,
    reason = "the test server uses thread-local HTTP futures"
)]
async fn enqueue_inference(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
    setup: &TestTenant,
    provider_url: &str,
) -> (Uuid, Uuid) {
    use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;

    let auth = format!("Bearer {}", setup.api_key);
    request
        .put("/api/workspace/llm-provider")
        .add_header("Authorization", &auth)
        .json(
            &serde_json::json!({"base_url":provider_url,"model":"test-model","api_key":"sk-test"}),
        )
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let response = request
        .post("/api/schemas/active/note/infer-fill")
        .add_header("Authorization", &auth)
        .await;
    response.assert_status_ok();
    let job_id = response.json::<serde_json::Value>()["inference_job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dispatch = outbox::Entity::find()
        .filter(outbox::Column::WorkspaceId.eq(setup.workspace_id))
        .all(&ctx.db)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.payload["job_id"] == job_id)
        .expect("infer-fill dispatch");
    (job_id.parse().expect("inference job UUID"), dispatch.id)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the same reviewer crosses implicit deny, explicit deny, detached, and allowed policies before comparing REST and MCP proposal results"
)]
async fn proposals_can_be_listed_and_discarded() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let session = crate::controllers::mcp::initialize(&request).await;
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        create_inference_candidate(&request, &setup).await;
        let rejected_job = create_completed_proposal(&request, &ctx, &setup, "reject me".into()).await;
        let discarded_job = create_completed_proposal(&request, &ctx, &setup, "discard me".into()).await;

        let iam_key = crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id).await;
        let member = crate::requests::fixtures::create_member(&request, &ctx, setup.tenant_id, "proposal-reviewer").await;
        let key = crate::requests::fixtures::create_key(
            &ctx.db, setup.workspace_id,
            Some(member.id),
        ).await.unwrap();
        let document = serde_json::json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow",
            "Action":["inference:GetInferenceJob","inference:ListInferenceProposals","inference:DiscardInferenceProposals","inference:DiscardInferenceProposals","inference:GetInferenceConfirmation"],
            "Resource":[format!("yrn:workspace:{}:{}", setup.tenant_id, setup.workspace_id)]}]});
        let policy = request.post("/api/policies").add_header("Authorization", format!("Bearer {iam_key}"))
            .json(&serde_json::json!({"name":"proposal-reviewer","document":document})).await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"].as_str().unwrap().to_owned();
        let attachment = format!("/api/users/{}/policies/{policy_id}", member.id);
        for mode in ["implicit", "deny", "detached"] {
            if mode == "deny" {
                request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
                let mut denied = document.clone();
                denied["Statement"][0]["Effect"] = serde_json::json!("Deny");
                crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &denied).await;
            } else if mode == "detached" {
                request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
            for path in [format!("/api/inference-jobs/{rejected_job}"),
                format!("/api/inference-jobs/{rejected_job}/proposals"),
                format!("/api/inference-jobs/confirmations/{}", Uuid::new_v4())] {
                request.get(&path).add_header("Authorization", format!("Bearer {}", key.plaintext))
                    .await.assert_status(StatusCode::FORBIDDEN);
            }
            for action in ["discard"] {
                request.post(&format!("/api/inference-jobs/{rejected_job}/{action}"))
                    .add_header("Authorization", format!("Bearer {}", key.plaintext))
                    .await.assert_status(StatusCode::FORBIDDEN);
            }
            for (index, name) in ["get_inference_job", "list_inference_proposals", "get_inference_confirmation",
                "discard_inference_proposals", "confirm_inference_proposals"].into_iter().enumerate() {
                let arguments = if name == "get_inference_confirmation" {
                    serde_json::json!({"confirmation_job_id":rejected_job})
                } else {
                    serde_json::json!({"inference_job_id":rejected_job})
                };
                let mcp = crate::controllers::mcp::mcp_call(&request, &session, &key.plaintext, i64::try_from(index).unwrap() + 10, "tools/call",
                    serde_json::json!({"name":name,"arguments":arguments})).await;
                assert_eq!(mcp["result"]["structuredContent"]["error"]["code"], "access_denied", "{name}: {mcp}");
            }
        }
        crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &document).await;
        request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        request.get(&format!("/api/inference-jobs/{rejected_job}"))
            .add_header("Authorization", format!("Bearer {}", key.plaintext)).await.assert_status_ok();
        request.get(&format!("/api/inference-jobs/confirmations/{}", Uuid::new_v4()))
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .await.assert_status(StatusCode::NOT_FOUND);

        let listed = request
            .get(&format!("/api/inference-jobs/{rejected_job}/proposals"))
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .await;
        assert_eq!(
            listed.status_code(),
            StatusCode::OK,
            "response: {:?}",
            listed.text()
        );
        let proposals: serde_json::Value = listed.json();
        let mcp = crate::controllers::mcp::mcp_call(&request, &session, &key.plaintext, 30, "tools/call",
            serde_json::json!({"name":"list_inference_proposals","arguments":{"inference_job_id":rejected_job}})).await;
        assert_eq!(crate::controllers::mcp::tool_result_json(&mcp), proposals);
        assert_eq!(proposals.as_array().unwrap().len(), 1);
        assert!(proposals[0]["proposal_id"].as_str().is_some());
        assert_eq!(proposals[0]["inference_job_id"], rejected_job.to_string());
        assert_eq!(proposals[0]["status"], "pending");
        assert_eq!(proposals[0]["proposed"], "reject me");
        let unchanged = request.get(&format!("/api/inference-jobs/{discarded_job}/proposals"))
            .add_header("Authorization", format!("Bearer {}", key.plaintext)).await;
        unchanged.assert_status_ok();
        assert_eq!(unchanged.json::<serde_json::Value>()[0]["status"], "pending");

        let rejected = request
            .post(&format!("/api/inference-jobs/{rejected_job}/discard"))
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .await;
        assert_eq!(
            rejected.status_code(),
            StatusCode::OK,
            "response: {:?}",
            rejected.text()
        );
        let rejected: serde_json::Value = rejected.json();
        assert_eq!(rejected["inference_job_id"], rejected_job.to_string());
        assert_eq!(rejected["changed"], 1);

        let discarded = request
            .post(&format!("/api/inference-jobs/{discarded_job}/discard"))
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .await;
        assert_eq!(
            discarded.status_code(),
            StatusCode::OK,
            "response: {:?}",
            discarded.text()
        );
        assert_eq!(discarded.json::<serde_json::Value>()["changed"], 1);
    })
    .await;
}

#[tokio::test]
async fn proposals_cannot_be_listed_by_another_tenant() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        create_inference_candidate(&request, &setup).await;
        let rejected_job =
            create_completed_proposal(&request, &ctx, &setup, "reject me".into()).await;
        let rejected = request
            .post(&format!("/api/inference-jobs/{rejected_job}/discard"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        rejected.assert_status_ok();
        let other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        assert_ne!(setup.tenant_id, other.tenant_id);
        let denied = request
            .get(&format!("/api/inference-jobs/{rejected_job}/proposals"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await;
        assert_eq!(
            denied.status_code(),
            StatusCode::NOT_FOUND,
            "response: {:?}",
            denied.text()
        );
    })
    .await;
}

#[tokio::test]
async fn queued_and_exhausted_inference_jobs_cannot_confirm_proposals() {
    use std::sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    };

    use axum::{Json, Router, response::IntoResponse, routing::post};
    use serde_json::{Value, json};
    use yorishiro::models::queue_job_lifecycles::{Entity as Lifecycle, MAX_ATTEMPTS};

    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        create_inference_candidate(&request, &setup).await;
        let calls = Arc::new(AtomicI32::new(0));
        let counted = calls.clone();
        let provider = crate::http_stub::HttpStub::start(Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let counted = counted.clone();
                async move {
                    if body["messages"][0]["content"]
                        .as_str()
                        .unwrap()
                        .contains("provider check")
                    {
                        return Json(json!({"choices":[{"message":{"content":"{}"}}]}))
                            .into_response();
                    }
                    counted.fetch_add(1, Ordering::Relaxed);
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }),
        ))
        .await;
        let (job_id, lifecycle_id) = enqueue_inference(&request, &ctx, &setup, &provider.url).await;
        let path = format!("/api/inference-jobs/{job_id}");
        let auth = format!("Bearer {}", setup.api_key);
        let confirm = format!("{path}/confirm");
        request
            .post(&confirm)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);

        crate::requests::jobs::fail_via_api(&request, &ctx, lifecycle_id, &setup.api_key, &path)
            .await;
        assert_eq!(calls.load(Ordering::Relaxed), MAX_ATTEMPTS);
        let lifecycle = Lifecycle::find_by_id(lifecycle_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lifecycle.status, "failed");
        assert_eq!(lifecycle.attempt, MAX_ATTEMPTS);
        assert!(lifecycle.lease_until.is_none());
        let job = rows::Entity::find_by_id(job_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.attempt, lifecycle.attempt);
        let response = request.get(&path).add_header("Authorization", &auth).await;
        response.assert_status_ok();
        let status = response.json::<Value>();
        assert_eq!(status["status"], "failed");
        assert!(
            status["error"]
                .as_str()
                .is_some_and(|error| error.contains("500"))
        );
        request
            .post(&confirm)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        let proposals = request
            .get(&format!("{path}/proposals"))
            .add_header("Authorization", &auth)
            .await;
        proposals.assert_status_ok();
        assert_eq!(proposals.json::<Value>(), json!([]));
    })
    .await;
}

/// The status endpoint returns the same `inference_job_id` as the submission endpoint.
#[tokio::test]
async fn infer_job_status_is_on_its_own_path_not_colliding_with_infer_fill() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let provider = crate::http_stub::llm_provider().await;
        let put_key = request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": provider.url,
                "model": "gpt-4o-mini",
                "api_key": "sk-test-key"
            }))
            .await;
        assert_eq!(
            put_key.status_code(),
            StatusCode::NO_CONTENT,
            "response: {:?}",
            put_key.text()
        );

        let create_schema = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "name": "article",
                "entity_types": {
                    "article": {
                        "fields": {
                            "title": { "type": "string", "required": true },
                            "body": { "type": "string" }
                        }
                    }
                }
            }))
            .await;
        assert_eq!(
            create_schema.status_code(),
            201,
            "response: {:?}",
            create_schema.text()
        );

        let create_entity = request
            .post("/api/entities")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "schema_name": "article",
                "entity_type": "article",
                "data": { "title": "hello", "body": "world" }
            }))
            .await;
        assert_eq!(
            create_entity.status_code(),
            201,
            "response: {:?}",
            create_entity.text()
        );

        let infer = request
            .post("/api/schemas/active/article/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            infer.status_code(),
            200,
            "infer-fill must return an inference_job_id: {:?}",
            infer.text()
        );
        let infer_body: serde_json::Value = infer.json();
        assert_eq!(infer_body["status"], "queued");
        let job_id = infer_body["inference_job_id"]
            .as_str()
            .expect("response must contain an inference_job_id string");

        let status = request
            .get(&format!("/api/inference-jobs/{job_id}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            status.status_code(),
            200,
            "status must resolve on /api/inference-jobs/{{job_id}}: {:?}",
            status.text()
        );
        let status_body: serde_json::Value = status.json();
        assert_eq!(status_body["inference_job_id"].as_str().unwrap(), job_id);

        // A GET on the infer-fill path must not reach infer_job_status.
        // Axum answers 405 or 404 depending on how it resolves the route.
        let get_on_infer_fill = request
            .get("/api/schemas/active/test/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert!(
            get_on_infer_fill.status_code() != 200
                || get_on_infer_fill.json::<serde_json::Value>()["inference_job_id"]
                    != serde_json::json!("test"),
            "the POST path must not serve job status"
        );
    })
    .await;
}

/// A dispatch failure rolls back the job together with its durable dispatch records.
#[tokio::test]
async fn infer_fill_dispatch_failure_rolls_back_job() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let provider = crate::http_stub::llm_provider().await;
        let put_key = request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": provider.url,
                "model": "gpt-4o-mini",
                "api_key": "sk-test-key"
            }))
            .await;
        assert_eq!(put_key.status_code(), StatusCode::NO_CONTENT);

        request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "name": "article",
                "entity_types": {"article": {"fields": {"title": {"type": "string", "required": true}}}}
            }))
            .await
            .assert_status(StatusCode::CREATED);

        // Direct write (c): deterministic fault injection refusing every dispatch, isolated from other tests and using real enqueue.
        let fault = match ctx.db.get_database_backend() {
            DbBackend::Postgres => "ALTER TABLE queue_job_dispatch_outbox ADD CONSTRAINT refuse_test_dispatch CHECK (false)",
            DbBackend::Sqlite => "CREATE TRIGGER refuse_test_dispatch BEFORE INSERT ON queue_job_dispatch_outbox BEGIN SELECT RAISE(ABORT, 'refuse_test_dispatch'); END",
            backend => panic!("unsupported test backend: {backend:?}"),
        };
        ctx.db.execute_unprepared(fault).await.unwrap();

        let response = request
            .post("/api/schemas/active/article/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);

        let jobs = rows::Entity::find()
            .filter(rows::Column::WorkspaceId.eq(setup.workspace_id))
            .all(&ctx.db)
            .await
            .unwrap();
        assert!(jobs.is_empty(), "failed enqueue must not leave an orphan job");
    })
    .await;
}

#[tokio::test]
async fn inference_status_polling_preserves_all_wire_values() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut jobs = Vec::new();

        let queued = Uuid::new_v4();
        inference_jobs::create(&ctx.db, queued, setup.workspace_id, "notes")
            .await
            .expect("create queued job");
        jobs.push((queued, InferenceJobStatus::Queued));

        let completed = Uuid::new_v4();
        inference_jobs::create(&ctx.db, completed, setup.workspace_id, "notes")
            .await
            .expect("create completed job");
        assert!(inference_jobs::claim(&ctx.db, completed).await.unwrap());
        crate::ee::inference_fixtures::complete(&ctx.db, completed, 3, 1)
            .await
            .expect("complete job");
        jobs.push((completed, InferenceJobStatus::Completed));

        let failed = Uuid::new_v4();
        inference_jobs::create(&ctx.db, failed, setup.workspace_id, "notes")
            .await
            .expect("create failed job");
        assert!(inference_jobs::claim(&ctx.db, failed).await.unwrap());
        crate::ee::inference_fixtures::fail(&ctx.db, failed, "provider failed")
            .await
            .expect("fail job");
        jobs.push((failed, InferenceJobStatus::Failed));

        let running = Uuid::new_v4();
        inference_jobs::create(&ctx.db, running, setup.workspace_id, "notes")
            .await
            .expect("create running job");
        assert!(inference_jobs::claim(&ctx.db, running).await.unwrap());
        jobs.push((running, InferenceJobStatus::Running));

        for (job_id, expected) in jobs {
            let response = request
                .get(&format!("/api/inference-jobs/{job_id}"))
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::OK,
                "response: {:?}",
                response.text()
            );
            let body: serde_json::Value = response.json();
            assert_eq!(body["status"], expected.as_db_str());
            if expected == InferenceJobStatus::Completed {
                assert_eq!(body["applied"], 0);
                assert_eq!(body["proposed"], 3);
                assert_eq!(body["skipped"], 1);
            } else if expected == InferenceJobStatus::Failed {
                assert_eq!(body["error"], "provider failed");
                assert!(body["applied"].is_null());
                assert!(body["skipped"].is_null());
            } else {
                assert!(body["applied"].is_null());
                assert!(body["skipped"].is_null());
            }
        }
    })
    .await;
}

/// The worker runs outside any request and the queued job names only the workspace, so it finds the tenant itself; the two ids differ here.
#[tokio::test]
async fn the_infer_fill_worker_runs_against_a_workspace_that_is_not_its_tenant() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        assert_ne!(setup.tenant_id, setup.workspace_id);
        crate::requests::fixtures::rest_create_entity(&request, &setup).await;
        let provider = crate::http_stub::llm_provider().await;
        let key = request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": format!("{}/", provider.url),
                "model": "gpt-4o-mini",
                "api_key": "sk-secret-value"
            }))
            .await;
        assert_eq!(key.status_code(), StatusCode::NO_CONTENT);

        let response = request
            .post("/api/schemas/active/note/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        response.assert_status(StatusCode::OK);
        let job_id = response.json::<serde_json::Value>()["inference_job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let lifecycle = yorishiro::models::queue_job_lifecycles::Entity::find()
            .filter(
                yorishiro::models::queue_job_lifecycles::Column::WorkspaceId.eq(setup.workspace_id),
            )
            .filter(yorishiro::models::queue_job_lifecycles::Column::JobName.eq("infer_fill"))
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("infer-fill dispatch records a lifecycle");
        let path = format!("/api/inference-jobs/{job_id}");
        crate::requests::jobs::finish_via_api(&request, &ctx, lifecycle.id, &setup.api_key, &path)
            .await;
        let response = request
            .get(&path)
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        response.assert_status(StatusCode::OK);
        let completed = response.json::<serde_json::Value>();
        assert_eq!(completed["status"], "completed", "{completed}");
        assert!(completed["error"].is_null(), "{completed}");
    })
    .await;
}

#[tokio::test]
async fn the_infer_fill_scope_carries_the_workspaces_tenant() {
    use sea_orm::ConnectionTrait;
    use yorishiro::edition::ee::workers::infer_fill::open_workspace_scope;

    // The settings are PostgreSQL session settings that row-level security reads.
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        assert_ne!(setup.tenant_id, setup.workspace_id);

        let txn = open_workspace_scope(&ctx, setup.workspace_id)
            .await
            .expect("open the scope");
        let settings = sea_orm::sea_query::Query::select()
            .expr_as(
                sea_orm::sea_query::Func::cust(sea_orm::sea_query::Alias::new("current_setting"))
                    .arg("app.current_tenant"),
                sea_orm::sea_query::Alias::new("tenant"),
            )
            .expr_as(
                sea_orm::sea_query::Func::cust(sea_orm::sea_query::Alias::new("current_setting"))
                    .arg("app.current_workspace"),
                sea_orm::sea_query::Alias::new("workspace"),
            )
            .to_owned();
        let row = txn
            .query_one_raw(sea_orm::DatabaseBackend::Postgres.build(&settings))
            .await
            .expect("read the settings")
            .expect("one row");
        let tenant: String = row.try_get("", "tenant").unwrap();
        let workspace: String = row.try_get("", "workspace").unwrap();
        assert_eq!(tenant, setup.tenant_id.to_string());
        assert_eq!(workspace, setup.workspace_id.to_string());
        txn.rollback().await.expect("release the worker scope");

        let unknown = open_workspace_scope(&ctx, Uuid::new_v4()).await;
        assert!(
            unknown.is_err(),
            "a workspace that does not exist has no scope"
        );
    })
    .await;
}

/// `infer-fill` for a schema the workspace does not define returns 404 and creates no job.
#[tokio::test]
async fn infer_fill_for_an_unknown_schema_is_not_found_and_queues_nothing() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let response = request
            .post("/api/schemas/active/does-not-exist/infer-fill")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::NOT_FOUND,
            "{:?}",
            response.text()
        );
        let jobs = rows::Entity::find()
            .filter(rows::Column::WorkspaceId.eq(setup.workspace_id))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(jobs.len(), 0);
    })
    .await;
}
