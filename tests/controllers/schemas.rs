use crate::requests::boot_request;
use axum::http::StatusCode;
use yorishiro::App;

use crate::requests::fixtures::{TenantArgs, TestTenant};

mod deletion;

#[tokio::test]
async fn schema_fixed_names_are_immutable_and_unique_in_the_tenant() {
    use serde_json::{Value, json};

    use crate::requests::fixtures::{issue_access_key, issue_tenant_key, rest_create_workspace};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let mut definition = json!({
            "schema_name": "Inventory",
            "name": "definition-v1",
            "entity_types": {"item": {"fields": {"label": {"type": "string"}}}}
        });
        let id = create_schema_version(&request, &tenant.api_key, &definition).await;
        definition["schema_name"] = json!("Renamed");
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&definition)
            .await
            .assert_status(StatusCode::CONFLICT);
        definition.as_object_mut().unwrap().remove("schema_name");
        definition["name"] = json!("definition-v2");
        assert_eq!(
            create_schema_version(&request, &tenant.api_key, &definition).await,
            id
        );
        let body = request
            .get(&format!("/api/schemas/{id}"))
            .add_header("Authorization", auth)
            .await;
        body.assert_status_ok();
        assert_eq!(body.json::<Value>()["name"], "Inventory");
        assert_eq!(body.json::<Value>()["active_version"], 2);

        let tenant_key = issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let second = rest_create_workspace(&request, &tenant_key).await;
        let second_key = issue_access_key(&ctx, second, tenant.owner_id).await;
        definition["schema_name"] = json!("iNVENTORY");
        request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {second_key}"))
            .json(&definition)
            .await
            .assert_status(StatusCode::CONFLICT);
    })
    .await;
}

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
        create_schema_version(&request, &key, &definition).await;
        create_schema_version(&request, &key, &definition).await;
        let versions = format!("/api/schemas/{v1_id}/versions");

        request
            .delete(&format!("{versions}/2"))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let read_key = crate::requests::fixtures::issue_access_key(
            &ctx,
            workspace_id,
            crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant_id).await,
        )
        .await;
        request
            .delete(&format!("{versions}/2"))
            .add_header("Authorization", format!("Bearer {read_key}"))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        request
            .delete(&format!("{versions}/3"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::CONFLICT);

        // The workspace no longer pins its first version.
        request
            .delete(&format!("{versions}/1"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let barrier = tokio::sync::Barrier::new(2);
        let delete = async || {
            barrier.wait().await;
            request
                .delete(&format!("{versions}/2"))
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
            .get(&format!("{versions}/2"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);

        // Entities referencing a version block its deletion after it is archived.
        let entity = request
            .post("/api/entities")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({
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
            .delete(&format!("{versions}/3"))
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
async fn create_schema_rejects_an_unknown_template_id() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant { api_key: key, .. } =
            TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({ "template_id": uuid::Uuid::new_v4() }))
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

/// A `template_id` names a row in the tenant's own library, and resolving it stamps `origin_template_id`/`origin_status`/`origin_snapshot` onto the created schema.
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
                "title": name,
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
                "title": name,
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

/// A workspace has one schema: a definition with another name is its next version (the name follows the definition), so the workspace always has one active version.
#[tokio::test]
async fn a_workspace_keeps_one_schema_whatever_a_new_definition_is_called() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant { api_key: key, .. } =
            TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {key}");
        let first = request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&crate::requests::fixtures::note_schema("first", false))
            .await;
        first.assert_status(StatusCode::CREATED);
        let second = request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&crate::requests::fixtures::note_schema("second", false))
            .await;
        second.assert_status(StatusCode::CREATED);
        let second = second.json::<serde_json::Value>();
        assert_eq!(second["schema"]["name"], "second");
        assert_eq!(second["schema"]["version"], 2);

        let listed = request
            .get("/api/schemas")
            .add_header("Authorization", &auth)
            .await;
        let active = listed
            .json::<Vec<serde_json::Value>>()
            .into_iter()
            .filter(|schema| schema["status"] == "active")
            .count();
        assert_eq!(active, 1);
        let active = request
            .get("/api/schemas/active")
            .add_header("Authorization", &auth)
            .await;
        active.assert_status_ok();
        assert_eq!(active.json::<serde_json::Value>()["name"], "second");
    })
    .await;
}
