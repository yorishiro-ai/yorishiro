//! Every REST request and MCP call leaves rows in the durable, append-only trail.

use axum::http::StatusCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{Value, json};
use yorishiro::models::api_events::{Entity, Model};

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

async fn events_of(ctx: &loco_rs::app::AppContext, request_id: &str) -> Vec<Model> {
    Entity::find()
        .filter(yorishiro::models::_entities::api_events::Column::RequestId.eq(request_id))
        .order_by_asc(yorishiro::models::_entities::api_events::Column::Id)
        .all(&ctx.db)
        .await
        .expect("read the trail")
}

async fn root_key(ctx: &loco_rs::app::AppContext, tenant: &TestTenant) -> String {
    crate::requests::fixtures::issue_tenant_key(ctx, tenant.tenant_id, tenant.owner_id).await
}

#[tokio::test]
async fn a_read_and_a_write_record_who_when_where_what_and_the_outcome() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let bearer = format!("Bearer {}", root_key(&ctx, &tenant).await);

        request
            .get("/api/workspaces")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-read")
            .add_header("user-agent", "trail-agent/1")
            .await
            .assert_status_ok();
        let read = events_of(&ctx, "trail-read").await;
        assert_eq!(read.len(), 1, "a read leaves one completed row");
        let row = &read[0];
        assert_eq!(row.phase, "completed");
        assert_eq!(row.transport, "rest");
        assert_eq!(row.event_name, "GET /api/workspaces");
        assert!(row.read_only);
        assert_eq!(row.user_agent, "trail-agent/1");
        assert_eq!(row.outcome.as_deref(), Some("success"));
        assert_eq!(row.status_code, Some(200));
        assert_eq!(row.tenant_id, Some(tenant.tenant_id));
        assert!(row.user_id.is_some());
        assert!(row.access_key_id.is_some());
        assert!(row.caller.as_deref().unwrap().starts_with("yrn:iam:"));
        assert!(row.latency_ms.is_some());

        let created = request
            .post("/api/workspaces")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-write")
            .json(&json!({"resource_tags":{"Name":"trail-workspace"}}))
            .await;
        let write = events_of(&ctx, "trail-write").await;
        let phases: Vec<_> = write.iter().map(|row| row.phase.as_str()).collect();
        assert_eq!(
            phases,
            ["started", "completed"],
            "a write is recorded before it runs, once it has an identity, and when it ends"
        );
        assert_eq!(write[0].tenant_id, Some(tenant.tenant_id));
        assert_eq!(write[1].tenant_id, Some(tenant.tenant_id));
        assert_eq!(write[0].caller, write[1].caller);
        assert!(write.iter().all(|row| !row.read_only));
        assert!(write[..1].iter().all(|row| row.outcome.is_none()));
        assert_eq!(
            write[1].status_code,
            Some(i32::from(created.status_code().as_u16()))
        );
        assert!(
            write[1]
                .permissions
                .as_array()
                .unwrap()
                .iter()
                .any(|check| check
                    .as_str()
                    .unwrap()
                    .starts_with("workspace:CreateWorkspace "))
        );
    })
    .await;
}

#[tokio::test]
async fn calls_with_no_resolvable_tenant_are_not_stored() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        request
            .get("/api/workspaces")
            .add_header("x-request-id", "trail-anonymous")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        request
            .get("/api/workspaces?secret=query-sentinel")
            .add_header("Authorization", "Bearer ysr_sentinel-presented-key")
            .add_header("x-request-id", "trail-bad-key")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        for id in ["trail-anonymous", "trail-bad-key"] {
            assert_eq!(events_of(&ctx, id).await, Vec::new(), "{id}");
        }
        let everything =
            serde_json::to_string(&Entity::find().all(&ctx.db).await.unwrap()).unwrap();
        assert!(!everything.contains("sentinel"));
    })
    .await;
}

#[tokio::test]
async fn refused_keys_and_sign_ins_are_filed_under_the_tenant_they_name() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let (key_id, _) = tenant.api_key.split_once('_').unwrap();
        request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {key_id}_wrong"))
            .add_header("x-request-id", "trail-wrong-secret")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        request
            .post("/auth/tenant/login")
            .add_header("x-request-id", "trail-wrong-password")
            .json(&json!({"tenant_id":tenant.tenant_id,"user_name":"nobody","password":"wrong-password"}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", format!("Bearer {key_id}_wrong"))
            .add_header("x-request-id", "trail-mcp-refused")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        for id in [
            "trail-wrong-secret",
            "trail-wrong-password",
            "trail-mcp-refused",
        ] {
            let rows = events_of(&ctx, id).await;
            assert_eq!(rows.len(), 1, "{id}");
            assert_eq!(rows[0].tenant_id, Some(tenant.tenant_id), "{id}");
            assert_eq!(rows[0].caller, None, "{id}");
            assert_eq!(rows[0].outcome.as_deref(), Some("denied"), "{id}");
        }
    })
    .await;
}

#[tokio::test]
async fn mcp_calls_leave_the_envelope_and_the_tool_call() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = root_key(&ctx, &tenant).await;
        let session = crate::controllers::mcp::initialize(&request, &tenant.api_key).await;
        let called = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("MCP-Session-Id", &session)
            .add_header("MCP-Protocol-Version", "2025-03-26")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_header("x-request-id", "trail-mcp")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_workspaces","arguments":{}}}))
            .await;
        called.assert_status_ok();
        let rows = events_of(&ctx, "trail-mcp").await;
        let tool: Vec<_> = rows.iter().filter(|row| row.transport == "mcp").collect();
        assert_eq!(tool.len(), 1);
        assert_eq!(tool[0].event_name, "list_workspaces");
        assert!(tool[0].read_only);
        assert_eq!(tool[0].outcome.as_deref(), Some("success"));
        assert_eq!(tool[0].tenant_id, Some(tenant.tenant_id));
        assert!(rows.iter().any(|row| row.transport == "mcp_http"
            && row.event_name == "POST /mcp"
            && row.tenant_id == Some(tenant.tenant_id)));
        let listed = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("MCP-Session-Id", &session)
            .add_header("MCP-Protocol-Version", "2025-03-26")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_header("x-request-id", "trail-mcp-list")
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}))
            .await;
        listed.assert_status_ok();
        let audit = crate::controllers::mcp::call_tool(
            &request, &session, &key, "list_api_events", json!({"request_id":"trail-mcp-list"}),
        ).await;
        let events = crate::controllers::mcp::tool_result_json(&audit);
        assert!(events.as_array().unwrap().iter().any(|row| {
            row["transport"] == "mcp" && row["event_name"] == "tools/list"
                && row["read_only"] == true && row["tenant_id"] == json!(tenant.tenant_id)
        }), "{events}");
    })
    .await;
}

#[tokio::test]
async fn mcp_prompt_discovery_records_outcomes_without_prompt_arguments() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = root_key(&ctx, &tenant).await;
        let session = crate::controllers::mcp::initialize(&request, &key).await;
        for (id, method, params, outcome) in [
            ("trail-prompts-list", "prompts/list", json!({}), "success"),
            (
                "trail-prompts-get",
                "prompts/get",
                json!({"name":"design_schema","arguments":{"purpose":"private-purpose"}}),
                "success",
            ),
            (
                "trail-prompts-error",
                "prompts/get",
                json!({"name":"design_schema"}),
                "failed",
            ),
        ] {
            let response = request
                .post("/mcp")
                .add_header("Accept", "application/json, text/event-stream")
                .add_header("MCP-Session-Id", &session)
                .add_header("MCP-Protocol-Version", "2025-03-26")
                .add_header("Authorization", format!("Bearer {key}"))
                .add_header("x-request-id", id)
                .json(&json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}))
                .await;
            response.assert_status_ok();
            let body = crate::controllers::mcp::rpc_body(&response.text());
            assert_eq!(body.get("error").is_some(), outcome == "failed", "{body}");
            let rows = events_of(&ctx, id).await;
            let row = rows
                .iter()
                .find(|row| row.transport == "mcp")
                .expect("MCP event");
            assert_eq!(row.event_name, method);
            assert_eq!(row.phase, "completed");
            assert_eq!(row.outcome.as_deref(), Some(outcome));
            assert!(row.read_only);
            assert_eq!(row.tenant_id, Some(tenant.tenant_id));
            assert!(
                !serde_json::to_string(&rows)
                    .unwrap()
                    .contains("private-purpose")
            );
        }
    })
    .await;
}

#[tokio::test]
async fn mcp_public_protocol_requests_are_audited() {
    use crate::controllers::mcp::rpc_body;

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let bearer = format!("Bearer {}", root_key(&ctx, &tenant).await);
        let initialized = request.post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "audit-initialize")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"audit-test","version":"1"}
            }})).await;
        initialized.assert_status_ok();
        let session = initialized.headers().get("MCP-Session-Id").unwrap().to_str().unwrap();
        let capabilities = rpc_body(&initialized.text())["result"]["capabilities"].clone();
        assert_eq!(capabilities.as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
            ["prompts", "tools"], "Update the MCP audit tests when publishing a capability");
        request.post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", &bearer)
            .add_header("MCP-Session-Id", session)
            .add_header("MCP-Protocol-Version", "2025-03-26")
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await.assert_status(StatusCode::ACCEPTED);
        let ping = request.post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", &bearer)
            .add_header("MCP-Session-Id", session)
            .add_header("MCP-Protocol-Version", "2025-03-26")
            .add_header("x-request-id", "audit-ping")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
        ping.assert_status_ok();
        assert!(rpc_body(&ping.text()).get("result").is_some());

        let discovered = request.post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", &bearer)
            .add_header("MCP-Protocol-Version", "2026-07-28")
            .add_header("Mcp-Method", "server/discover")
            .add_header("x-request-id", "audit-discover")
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"server/discover","params":{"_meta":{
                "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientInfo":{"name":"audit-test","version":"1"},
                "io.modelcontextprotocol/clientCapabilities":{}
            }}})).await;
        discovered.assert_status_ok();
        assert_eq!(rpc_body(&discovered.text())["result"]["capabilities"], capabilities);

        for (id, method) in [("audit-initialize", "initialize"), ("audit-ping", "ping"), ("audit-discover", "server/discover")] {
            let rows = events_of(&ctx, id).await;
            assert!(rows.iter().any(|row| row.transport == "mcp" && row.event_name == method
                && row.phase == "completed" && row.outcome.as_deref() == Some("success")),
                "missing method-level audit for {method}: {rows:?}");
        }
    }).await;
}

#[tokio::test]
async fn mcp_entity_access_can_be_filtered_by_entity_id() {
    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = root_key(&ctx, &tenant).await;
        let bearer = format!("Bearer {key}");
        crate::requests::fixtures::create_schema(
            &request,
            &bearer,
            &crate::requests::fixtures::general_notes(),
        )
        .await;
        let session = initialize(&request, &tenant.api_key).await;
        let created = call_tool(
            &request,
            &session,
            &key,
            "create_entity",
            json!({"entity_type":"note","data":{"title":"original"}}),
        )
        .await;
        let record = tool_result_json(&created);
        let id = record["entity_id"].as_str().unwrap();
        let data = json!({"title":"private-entity-title"});
        let result = call_tool(
            &request,
            &session,
            &key,
            "update_entity",
            json!({"entity_id":id,"data":data}),
        )
        .await;
        assert_eq!(tool_result_json(&result)["data"], data);
        let result = call_tool(
            &request,
            &session,
            &key,
            "get_entity",
            json!({"entity_id":id}),
        )
        .await;
        assert_eq!(tool_result_json(&result)["data"], data);

        let response = request
            .get(&format!("/api/api-events?resource={id}"))
            .add_header("Authorization", &bearer)
            .await;
        response.assert_status_ok();
        let rows = response.json::<Vec<Value>>();
        assert_eq!(rows.len(), 3, "{rows:?}");
        for name in ["create_entity", "get_entity", "update_entity"] {
            assert!(
                rows.iter().any(|row| row["event_name"] == name
                    && row["transport"] == "mcp"
                    && row["outcome"] == "success"),
                "{rows:?}"
            );
        }
        let creation = rows
            .iter()
            .find(|row| row["event_name"] == "create_entity")
            .unwrap();
        assert_eq!(
            creation["resources"],
            json!([{"action":"entity:CreateEntity","detail":{"entity_id":id,"entity_type":"note"}}])
        );
        assert!(
            !serde_json::to_string(&rows)
                .unwrap()
                .contains("private-entity-title")
        );
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn the_trail_is_listed_by_policy_and_only_for_the_callers_tenant() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            crate::requests::fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id)
                .await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator)
                .await;
        request
            .get("/api/workspaces")
            .add_header(
                "Authorization",
                format!("Bearer {}", root_key(&ctx, &other).await),
            )
            .add_header("x-request-id", "trail-other-tenant")
            .await
            .assert_status_ok();
        request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_header("x-request-id", "trail-own-tenant")
            .await
            .assert_status_ok();

        let listed = request
            .get("/api/api-events?limit=200")
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        listed.assert_status_ok();
        let events: Vec<Value> = listed.json();
        assert!(
            events
                .iter()
                .any(|event| event["request_id"] == "trail-own-tenant")
        );
        assert!(
            events
                .iter()
                .all(|event| event["request_id"] != "trail-other-tenant")
        );
        assert!(
            events
                .iter()
                .all(|event| event["tenant_id"] == tenant.tenant_id.to_string())
        );
        let one: Vec<Value> = request
            .get("/api/api-events?request_id=trail-own-tenant")
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .json();
        assert!(
            !one.is_empty()
                && one
                    .iter()
                    .all(|event| event["request_id"] == "trail-own-tenant")
        );

        let reader =
            crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await;
        let reader_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, reader).await;
        request
            .get("/api/api-events")
            .add_header("Authorization", format!("Bearer {reader_key}"))
            .await
            .assert_status_ok();
        let bare =
            crate::requests::fixtures::create_member(&request, &ctx, tenant.tenant_id, "no-policy")
                .await;
        let bare_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, bare.id).await;
        request
            .get("/api/api-events")
            .add_header("Authorization", format!("Bearer {bare_key}"))
            .await
            .assert_status(StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
async fn a_background_job_is_followed_from_its_request_to_its_end() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        request
            .get("/api/workspaces")
            .add_header(
                "Authorization",
                format!("Bearer {}", root_key(&ctx, &tenant).await),
            )
            .add_header("x-request-id", "trail-job")
            .await
            .assert_status_ok();
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .add_header("x-request-id", "trail-job")
            .text("")
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = crate::requests::fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            id,
            &tenant.api_key,
            &format!("/api/import-jobs/{id}"),
        )
        .await;
        let rows = events_of(&ctx, "trail-job").await;
        let job: Vec<_> = rows
            .iter()
            .filter(|row| row.event_name == "import" && row.phase == "completed")
            .collect();
        assert_eq!(
            job.len(),
            1,
            "the request's trail ends with the job: {rows:#?}"
        );
        let caller = rows
            .iter()
            .find(|row| row.event_name == "POST /api/import-jobs")
            .and_then(|row| row.caller.clone());
        assert!(caller.is_some());
        assert_ne!(rows[0].caller, caller);
        assert!(
            rows.iter()
                .filter(|row| row.transport == "job")
                .all(|row| row.invoked_by == caller && row.identity_type == "service"),
            "a job row names the caller of its request: {rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.transport == "job"
                && row.phase == "started"
                && row.attempt == Some(1)),
            "the attempt that ran the job is in the trail: {rows:#?}"
        );
        assert_eq!(job[0].job_id, Some(id));
        assert_eq!(job[0].event_name, "import");
        assert_eq!(job[0].tenant_id, Some(tenant.tenant_id));
        assert_eq!(job[0].workspace_id, Some(tenant.workspace_id));
        assert_eq!(job[0].outcome.as_deref(), Some("success"));
        assert!(rows.iter().any(|row| row.event_name == "dispatch.publish"
            && row.job_id == Some(id)
            && row.outcome.as_deref() == Some("success")));
        assert!(
            rows.iter()
                .any(|row| row.transport == "rest" && row.phase == "completed")
        );
    })
    .await;
}

#[tokio::test]
async fn the_trail_can_be_filtered_by_a_resource_and_a_correlation() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let bearer = format!("Bearer {}", root_key(&ctx, &tenant).await);
        let group = request
            .post("/api/groups")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-group")
            .json(&json!({"name": "filtered"}))
            .await;
        group.assert_status(StatusCode::CREATED);
        let group_id = group.json::<Value>()["group_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let by_resource = request
            .get(&format!("/api/api-events?resource={group_id}"))
            .add_header("Authorization", &bearer)
            .await;
        by_resource.assert_status_ok();
        let rows = by_resource.json::<Vec<Value>>();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["request_id"], "trail-group");
        assert_eq!(rows[0]["correlation_id"], "trail-group");
        for resource in [&group_id[..8], "filtered", "iam:CreateGroup", "%25"] {
            let other = request
                .get(&format!("/api/api-events?resource={resource}"))
                .add_header("Authorization", &bearer)
                .await;
            other.assert_status_ok();
            assert_eq!(other.json::<Vec<Value>>(), Vec::<Value>::new());
        }
        let by_correlation = request
            .get("/api/api-events?correlation_id=trail-group")
            .add_header("Authorization", &bearer)
            .await;
        assert_ne!(by_correlation.json::<Vec<Value>>(), Vec::<Value>::new());
    })
    .await;
}

#[tokio::test]
async fn iam_writes_keep_ids_without_names_or_policy_documents() {
    use yorishiro::models::_entities::api_events::Column;

    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
    use crate::requests::fixtures::policy_document;

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = root_key(&ctx, &tenant).await;
        let bearer = format!("Bearer {key}");
        let document = policy_document("Allow", &["iam:ListGroups"], &["*".to_owned()]);
        let group = request
            .post("/api/groups")
            .add_header("Authorization", &bearer)
            .json(&json!({"name": "private-group-initial"}))
            .await;
        group.assert_status(StatusCode::CREATED);
        request
            .post("/api/policies")
            .add_header("Authorization", &bearer)
            .json(&json!({"name": "private-rest-policy", "document": document}))
            .await
            .assert_status(StatusCode::CREATED);

        let session = initialize(&request, &tenant.api_key).await;
        tool_result_json(
            &call_tool(
                &request,
                &session,
                &key,
                "create_policy",
                json!({"name": "private-mcp-policy", "document": document}),
            )
            .await,
        );

        let rows = Entity::find()
            .filter(Column::Phase.eq("completed"))
            .filter(Column::EventName.is_in(["POST /api/policies", "create_policy"]))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        for row in rows {
            let trail = serde_json::to_string(&row).unwrap();
            for forbidden in ["private-", "iam:ListGroups", "2012-10-17"] {
                assert!(!trail.contains(forbidden), "{trail}");
            }
            let detail = row.resources[0]["detail"].as_object().unwrap();
            assert_eq!(detail.len(), 1);
            let (field, id) = detail.iter().next().unwrap();
            assert_eq!(field.as_str(), "policy_id");
            crate::requests::fixtures::uuid(id);
        }
    })
    .await;
}

#[tokio::test]
async fn the_trail_keeps_identifiers_and_paging_but_never_content() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let bearer = format!("Bearer {}", root_key(&ctx, &tenant).await);
        request
            .get(&format!(
                "/api/workspaces/{}?limit=5&name=secret-name&entity_id={}",
                tenant.workspace_id,
                uuid::Uuid::nil()
            ))
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-params")
            .await;
        let rest = &events_of(&ctx, "trail-params").await[0];
        assert_eq!(
            rest.request_parameters,
            json!({"limit": 5, "entity_id": uuid::Uuid::nil().to_string(), "path": [tenant.workspace_id.to_string()]})
        );

        request
            .get("/api/entities?limit=5&offset=5&entity_type=sec%72et&name=a%26b")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-paging")
            .await;
        assert_eq!(
            events_of(&ctx, "trail-paging").await[0].request_parameters,
            json!({"limit": 5, "offset": 5})
        );

        let session = crate::controllers::mcp::initialize(&request, &tenant.api_key).await;
        crate::controllers::mcp::call_tool(
            &request,
            &session,
            &root_key(&ctx, &tenant).await,
            "search_entities",
            json!({"query_text": "private words", "workspace_id": tenant.workspace_id, "limit": 3}),
        )
        .await;
        let rows = Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::EventName.eq("search_entities"))
            .all(&ctx.db)
            .await
            .unwrap();
        let params = &rows[0].request_parameters;
        assert_eq!(params["workspace_id"], tenant.workspace_id.to_string());
        assert_eq!(params["limit"], 3);
        assert!(!params.to_string().contains("private words"), "{params}");
    })
    .await;
}

#[tokio::test]
async fn a_failure_records_its_code_and_a_description_that_repeats_no_input() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let missing = uuid::Uuid::new_v4();
        request
            .get(&format!("/api/migration-jobs/{missing}"))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .add_header("x-request-id", "trail-404")
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let row = &events_of(&ctx, "trail-404").await[0];
        assert_eq!(row.outcome.as_deref(), Some("failed"));
        assert_eq!(row.error_code.as_deref(), Some("not_found"));
        assert_eq!(
            row.error_message.as_deref(),
            Some("The requested resource does not exist")
        );

        let session = crate::controllers::mcp::initialize(&request, &tenant.api_key).await;
        crate::controllers::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "get_migration_job",
            json!({"migration_job_id": missing}),
        )
        .await;
        let mcp = Entity::find()
            .filter(
                yorishiro::models::_entities::api_events::Column::EventName.eq("get_migration_job"),
            )
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mcp.error_code.as_deref(), Some("not_found"));
        assert_eq!(mcp.status_code, Some(404));
        assert!(
            !mcp.error_message
                .unwrap_or_default()
                .contains(&missing.to_string())
        );
    })
    .await;
}

#[tokio::test]
async fn a_failed_import_names_its_error_code_in_the_job_row() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .add_header("x-request-id", "trail-bad-import")
            .text("{\"kind\":\"entity\",\"record\":{\"leaked\":\"private-value\"}}\n")
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = crate::requests::fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        crate::requests::jobs::finish_job(
            &ctx,
            id,
            "failed",
            Some((&request, &tenant.api_key, &format!("/api/import-jobs/{id}"))),
        )
        .await;
        let rows = events_of(&ctx, "trail-bad-import").await;
        let end = rows
            .iter()
            .find(|row| row.event_name == "import" && row.phase == "completed")
            .expect("the job's end row");
        assert_eq!(end.outcome.as_deref(), Some("failed"));
        assert_eq!(end.error_code.as_deref(), Some("validation_failed"));
        assert!(
            !end.error_message
                .clone()
                .unwrap_or_default()
                .contains("private-value")
        );
    })
    .await;
}

#[tokio::test]
async fn audit_survives_disabled_logging_and_request_ids() {
    use crate::requests::boot_request_with;
    use yorishiro::models::_entities::api_events::Column;

    boot_request_with::<yorishiro::App, _, _>(
        &[
            ("server.middlewares.logger.enable", json!(false)),
            ("server.middlewares.request_id.enable", json!(false)),
        ],
        |request, ctx| async move {
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let key = root_key(&ctx, &tenant).await;
            let bearer = format!("Bearer {key}");

            for _ in 0..2 {
                request
                    .get("/api/workspaces")
                    .add_header("Authorization", &bearer)
                    .await
                    .assert_status_ok();
            }

            let rows = Entity::find()
                .filter(Column::TenantId.eq(tenant.tenant_id))
                .filter(Column::EventName.eq("GET /api/workspaces"))
                .filter(Column::Phase.eq("completed"))
                .all(&ctx.db)
                .await
                .expect("read the trail");
            assert_eq!(rows.len(), 2, "one completion per REST request");
            assert!(
                rows.iter()
                    .all(|row| row.outcome.as_deref() == Some("success"))
            );
            let ids: std::collections::HashSet<_> =
                rows.iter().map(|row| row.request_id.as_str()).collect();
            assert_eq!(ids.len(), 2, "each request must carry its own id: {ids:?}");
            assert!(
                ids.iter().all(|id| !id.is_empty() && *id != "req-id-none"),
                "a request id must still be assigned: {ids:?}"
            );

            let session = crate::controllers::mcp::initialize_with_request_id_layer(
                &request,
                &tenant.api_key,
                false,
            )
            .await;
            let result = crate::controllers::mcp::call_tool(
                &request,
                &session,
                &key,
                "list_entities",
                json!({}),
            )
            .await;
            assert_eq!(
                crate::controllers::mcp::tool_result_json(&result),
                json!([])
            );
            let tool = Entity::find()
                .filter(Column::TenantId.eq(tenant.tenant_id))
                .filter(Column::EventName.eq("list_entities"))
                .filter(Column::Phase.eq("completed"))
                .one(&ctx.db)
                .await
                .unwrap()
                .expect("the generated tool was audited");
            let correlated = events_of(&ctx, &tool.request_id).await;
            assert_eq!(correlated.len(), 2, "one envelope and one tool completion");
            assert!(
                correlated
                    .iter()
                    .any(|row| { row.transport == "mcp_http" && row.event_name == "POST /mcp" })
            );
            assert!(correlated.iter().any(|row| {
                row.transport == "mcp"
                    && row.event_name == "list_entities"
                    && row.outcome.as_deref() == Some("success")
            }));
        },
    )
    .await;
}

#[tokio::test]
async fn changes_can_be_found_by_the_id_of_what_changed() {
    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let bearer = format!("Bearer {}", root_key(&ctx, &tenant).await);
        let schema = crate::requests::fixtures::create_schema(
            &request,
            &bearer,
            &crate::requests::fixtures::task_management(),
        )
        .await;
        let mut ids = Vec::new();
        for (entity_type, data) in [
            ("task", json!({"title": "one"})),
            ("project", json!({"title": "two", "status": "active"})),
        ] {
            let record = request
                .post("/api/entities")
                .add_header("Authorization", &bearer)
                .json(&json!({"entity_type": entity_type, "data": data}))
                .await;
            record.assert_status(StatusCode::CREATED);
            ids.push(
                record.json::<Value>()["entity_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        let relation = request
            .post("/api/relations")
            .add_header("Authorization", &bearer)
            .json(&json!({"source_id": ids[0], "target_id": ids[1], "relation_type": "belongs_to"}))
            .await;
        relation.assert_status(StatusCode::CREATED);
        let relation_id = relation.json::<Value>()["relation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .delete(&format!("/api/relations/{relation_id}"))
            .add_header("Authorization", &bearer)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .patch("/api/entities")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-bulk")
            .json(&json!({"entity_ids": [ids[0]], "patch": {"title": "three"}}))
            .await
            .assert_status_ok();
        request
            .delete(&format!("/api/entities/{}", ids[1]))
            .add_header("Authorization", &bearer)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .post("/api/entities/batch-get")
            .add_header("Authorization", &bearer)
            .add_header("x-request-id", "trail-batch")
            .json(&json!({"entity_ids": [ids[1]]}))
            .await
            .assert_status_ok();

        let found = async |id: &str| {
            request
                .get(&format!("/api/api-events?resource={id}"))
                .add_header("Authorization", &bearer)
                .await
                .json::<Vec<Value>>()
                .iter()
                .map(|row| row["event_name"].as_str().unwrap().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let events = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let relation_events = found(&relation_id).await;
        assert_eq!(relation_events.len(), 2, "{relation_events:?}");
        assert!(relation_events.contains("POST /api/relations"));
        assert!(found(&ids[0]).await.contains("PATCH /api/entities"));
        assert!(found(&ids[1]).await.is_superset(&events(&[
            "DELETE /api/entities/{entity_id}",
            "POST /api/entities/batch-get",
        ])));
        let schema_id = schema["schema"]["schema_id"].as_str().unwrap();
        assert!(found(schema_id).await.contains("POST /api/schemas"));
    })
    .await;
}
