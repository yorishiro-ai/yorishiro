use crate::requests::boot_request;
use axum::http::StatusCode;
use yorishiro::App;
use yorishiro::data::templates::TEMPLATES;

use crate::requests::fixtures::{TenantArgs, TestTenant};

mod deletion;

#[tokio::test]
async fn introducing_an_enum_is_reported_as_breaking() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut schema = json!({
            "name": "enum-revision",
            "entity_types": {"note": {"fields": {"status": {"type": "string"}}}}
        });
        create_schema_version(&request, &tenant.api_key, &schema).await;
        schema["entity_types"]["note"]["fields"]["status"]["enum"] = json!(["open"]);
        let response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&schema)
            .await;
        response.assert_status(StatusCode::CREATED);
        assert_eq!(response.json::<Value>()["diff"]["is_breaking"], true);
    })
    .await;
}

/// Creates the next schema version from the definition and returns its id.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn create_schema_version(
    request: &loco_rs::TestServer,
    key: &str,
    definition: &serde_json::Value,
) -> String {
    let response = request
        .post("/api/schemas")
        .add_header("Authorization", format!("Bearer {key}"))
        .json(definition)
        .await;
    response.assert_status(StatusCode::CREATED);
    response.json::<serde_json::Value>()["schema"]["schema_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one version history exercises authorization, reference blockers, and racing deletes without rebuilding unrelated fixtures"
)]
async fn schema_deletion_refuses_active_versions_and_references() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant {
            api_key: key,
            workspace_id,
            tenant_id,
            ..
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let definition = serde_json::json!({
            "name": "delete-history",
            "entity_types": {
                "note": {
                    "fields": { "title": { "type": "string" } }
                }
            }
        });
        let v1_id = create_schema_version(&request, &key, &definition).await;
        let v2_id = create_schema_version(&request, &key, &definition).await;
        let v3_id = create_schema_version(&request, &key, &definition).await;

        request
            .delete(&format!("/api/schemas/{v2_id}"))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let read_key = crate::requests::fixtures::issue_access_key(
            &ctx,
            workspace_id,
            crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant_id).await,
        )
        .await;
        request
            .delete(&format!("/api/schemas/{v2_id}"))
            .add_header("Authorization", format!("Bearer {read_key}"))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        request
            .delete(&format!("/api/schemas/{v3_id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::CONFLICT);

        // v1 is archived but the workspace still binds it, so it is refused with the blocker named.
        let bound = request
            .delete(&format!("/api/schemas/{v1_id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        bound.assert_status(StatusCode::CONFLICT);
        assert!(
            bound.text().contains("workspaces"),
            "response: {:?}",
            bound.text()
        );

        let barrier = tokio::sync::Barrier::new(2);
        let delete = async || {
            barrier.wait().await;
            request
                .delete(&format!("/api/schemas/{v2_id}"))
                .add_header("Authorization", format!("Bearer {key}"))
                .await
        };
        let (first, second) = tokio::join!(delete(), delete());
        let mut statuses = [first.status_code().as_u16(), second.status_code().as_u16()];
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            [204, 404],
            "first: {}, second: {}",
            first.text(),
            second.text()
        );
        request
            .get(&format!("/api/schemas/{v2_id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);

        // Entities referencing a version block its deletion after it is archived.
        let entity = request
            .post("/api/entities")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({
                "schema_name": "delete-history",
                "entity_type": "note",
                "data": { "title": "kept" }
            }))
            .await;
        entity.assert_status(StatusCode::CREATED);
        let entity_id = entity.json::<serde_json::Value>()["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        create_schema_version(&request, &key, &definition).await;
        let blocked = request
            .delete(&format!("/api/schemas/{v3_id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        blocked.assert_status(StatusCode::CONFLICT);
        assert!(
            blocked.text().contains("entities"),
            "response: {:?}",
            blocked.text()
        );
        request
            .get(&format!("/api/entities/{entity_id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status_ok();

        request
            .delete(&format!("/api/schemas/{}", uuid::Uuid::new_v4()))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn create_schema_from_every_builtin_template() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant { api_key: key, .. } =
            TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        for template in TEMPLATES {
            let response = request
                .post("/api/schemas")
                .add_header("Authorization", format!("Bearer {key}"))
                .json(&serde_json::json!({ "template_id": template.id }))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::CREATED,
                "{}: {}",
                template.id,
                response.text()
            );
            let body: serde_json::Value = response.json();
            assert_eq!(body["schema"]["name"], template.id);
            if template.id == "task-management" {
                assert!(body["schema"]["definition"]["entity_types"]["task"].is_object());
            }
        }
    })
    .await;
}

#[tokio::test]
async fn create_schema_rejects_an_unknown_template_id() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant { api_key: key, .. } =
            TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({ "template_id": "no-such-template" }))
            .await;
        assert_eq!(
            response.status_code(),
            404,
            "response: {:?}",
            response.text()
        );
    })
    .await;
}

#[tokio::test]
async fn list_and_get_builtin_templates_agree_across_rest_and_mcp() {
    use serde_json::json;

    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;

        let member =
            crate::requests::fixtures::issue_member_key(&request, &ctx, tenant.tenant_id).await;
        request
            .get("/api/templates")
            .add_header("Authorization", format!("Bearer {member}"))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        let response = request
            .get("/api/templates")
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        let session = initialize(&request).await;
        let list = call_tool(
            &request,
            &session,
            &key,
            "list_builtin_templates",
            json!({}),
        )
        .await;
        assert_eq!(tool_result_json(&list), body);
        let denied = call_tool(
            &request,
            &session,
            &member,
            "list_builtin_templates",
            json!({}),
        )
        .await;
        assert_eq!(
            denied["result"]["structuredContent"]["error"]["code"],
            "access_denied"
        );
        let ids: Vec<&str> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["template_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "general-notes",
                "task-management",
                "creative-writing",
                "trpg-campaign",
                "game-dev-lore",
                "research-knowledge-base",
                "worldbuilding",
                "software-adr"
            ]
        );

        let response = request
            .get("/api/templates/task-management")
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        assert_eq!(body["name"], "task-management");
        let get = call_tool(
            &request,
            &session,
            &key,
            "get_builtin_template",
            json!({"template_id":"task-management"}),
        )
        .await;
        assert_eq!(tool_result_json(&get), body);

        let response = request
            .get("/api/templates/worldbuilding")
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        assert!(
            response.json::<serde_json::Value>()["description"]
                .as_str()
                .unwrap()
                .contains("Deprecated")
        );
    })
    .await;
}

/// A UUID `template_id` names a row in the tenant's own library rather than a built-in template, and resolving it stamps `origin_template_id`/`origin_status`/`origin_snapshot` onto the created schema.
#[tokio::test]
async fn create_schema_from_a_library_template_links_the_origin() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let name = format!("library-note-{}", uuid::Uuid::new_v4().simple());
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = tenant.api_key;
        let library_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;

        let response = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {library_key}"))
            .json(&serde_json::json!({
                "name": name,
                "definition": {
                    "name": name,
                    "entity_types": {
                        "note": { "fields": { "title": { "type": "string", "required": true } } }
                    }
                }
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let template_id = response.json::<serde_json::Value>()["template_id"]
            .as_str()
            .expect("created template ID")
            .to_owned();

        let response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({ "template_id": template_id }))
            .await;
        assert_eq!(
            response.status_code(),
            201,
            "response: {:?}",
            response.text()
        );
        let body: serde_json::Value = response.json();
        assert_eq!(body["schema"]["name"], name);
        assert_eq!(body["schema"]["origin_template_id"], template_id);
        assert_eq!(body["schema"]["origin_status"], "linked");
        assert!(
            body["schema"]["origin_snapshot"].is_object(),
            "body: {body}"
        );
    })
    .await;
}

/// A second version without an explicit origin inherits the template link from the previous active version.
#[tokio::test]
async fn a_second_version_with_no_origin_inherits_the_first_versions_link() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let name = format!("library-note-{}", uuid::Uuid::new_v4().simple());
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = tenant.api_key;
        let library_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;

        let response = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {library_key}"))
            .json(&serde_json::json!({
                "name": name,
                "definition": {
                    "name": name,
                    "entity_types": {
                        "note": { "fields": { "title": { "type": "string", "required": true } } }
                    }
                }
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let template_id = response.json::<serde_json::Value>()["template_id"]
            .as_str()
            .expect("created template ID")
            .to_owned();

        let response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({ "template_id": template_id }))
            .await;
        assert_eq!(
            response.status_code(),
            201,
            "response: {:?}",
            response.text()
        );

        let response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({
                "name": name,
                "entity_types": {
                    "note": {
                        "fields": {
                            "title": { "type": "string", "required": true },
                            "body": { "type": "string", "required": false }
                        }
                    }
                }
            }))
            .await;
        assert_eq!(
            response.status_code(),
            201,
            "response: {:?}",
            response.text()
        );
        let body: serde_json::Value = response.json();
        assert_eq!(body["schema"]["version"], 2);
        assert_eq!(
            body["schema"]["origin_template_id"], template_id,
            "the link to the library template must survive an edit with no explicit origin: {body}"
        );
        assert_eq!(body["schema"]["origin_status"], "linked");
    })
    .await;
}
