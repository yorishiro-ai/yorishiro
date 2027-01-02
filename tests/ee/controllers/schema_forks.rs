use crate::requests::boot_request;
use crate::requests::fixtures::{self, TenantArgs, TestTenant};
use axum::http::StatusCode;
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::_entities::{
    entity_entities, workspace_schema_fork_heads, workspace_schema_forks,
};
use yorishiro::models::iam::policy::Action;

// Fork heads are archived, so normal entity creation cannot reference them.
// Direct write (a): no operation creates an entity on an archived schema version.
async fn insert_reference(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
    schema_id: Uuid,
    schema_version: i32,
) -> Uuid {
    entity_entities::ActiveModel {
        workspace_id: ActiveValue::Set(workspace_id),
        schema_id: ActiveValue::Set(schema_id),
        schema_version: ActiveValue::Set(schema_version),
        entity_type: ActiveValue::Set("task".into()),
        data: ActiveValue::Set(serde_json::json!({"title": "reference"})),
        created_by: ActiveValue::Set(None),
        updated_by: ActiveValue::Set(None),
        ..Default::default()
    }
    .insert(&ctx.db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fork history covers copy and follow modes and checks that recorded heads cannot be rewritten"
)]
async fn schema_fork_crud_copy_follow_and_history_guards() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let TestTenant {
            tenant_id,
            workspace_id: source_workspace_id,
            owner_id,
            api_key: source_key,
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let schema_response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {source_key}"))
            .add_header("x-workspace-id", source_workspace_id.to_string())
            .json(&fixtures::task_management())
            .await;
        assert_eq!(schema_response.status_code(), StatusCode::CREATED);
        let schema: serde_json::Value = schema_response.json();
        let source_schema_id: Uuid = fixtures::uuid(&schema["schema"]["schema_id"]);

        let target = fixtures::create_workspace(&ctx, tenant_id, "target").await;
        let target_key = fixtures::issue_access_key(&ctx, target.id, owner_id).await;
        let read_key = fixtures::issue_access_key(
            &ctx,
            target.id,
            fixtures::create_iam_reader(&request, &ctx, tenant_id).await,
        )
        .await;

        let denied = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace_id,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        assert_eq!(denied.status_code(), StatusCode::FORBIDDEN);

        let created = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace_id,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        assert_eq!(
            created.status_code(),
            StatusCode::CREATED,
            "{}",
            created.text()
        );
        let fork: serde_json::Value = created.json();
        assert_eq!(
            fork["source_schema_id"].as_str().unwrap(),
            source_schema_id.to_string()
        );
        assert_eq!(fork["customized"], false);
        assert_eq!(fork["source_schema_version"], schema["schema"]["version"]);
        assert_eq!(fork["definition"], schema["schema"]["definition"]);
        let fork_id = fork["fork_id"].as_str().unwrap().to_owned();
        let original_head_id: Uuid = fixtures::uuid(&fork["fork_schema_id"]);
        let original_head_version =
            i32::try_from(fork["fork_schema_version"].as_i64().unwrap()).unwrap();
        // With the workspace inferred, `GetWorkspace` alone must not tell an existing fork from a missing one.
        let looker = fixtures::create_member(&request, &ctx, tenant_id, "looker").await;
        let root = fixtures::issue_tenant_key(&ctx, tenant_id, owner_id).await;
        let policy = fixtures::create_policy(
            &request,
            &format!("Bearer {root}"),
            "get-workspace",
            &fixtures::policy_document(
                "Allow",
                &[&Action::GetWorkspace.qualified()],
                &["*".to_owned()],
            ),
        )
        .await;
        request
            .put(&format!("/api/users/{}/policies/{policy}", looker.id))
            .add_header("Authorization", format!("Bearer {root}"))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let looker = fixtures::issue_tenant_key(&ctx, tenant_id, looker.id).await;
        let looker = format!("Bearer {looker}");
        let mut answers = Vec::new();
        for id in [fork_id.clone(), Uuid::new_v4().to_string()] {
            let path = format!("/api/schema-forks/{id}");
            let read = request.get(&path);
            let update = request
                .patch(&path)
                .json(&serde_json::json!({"definition": fork["definition"]}));
            let delete = request.delete(&path);
            for call in [read, update, delete] {
                let response = call.add_header("Authorization", &looker).await;
                response.assert_status(StatusCode::NOT_FOUND);
                answers.push(response.text());
            }
        }
        assert_eq!(answers[..3], answers[3..]);
        // One who may read the fork, but not the workspace, is told of the refusal.
        let reader = fixtures::create_member(&request, &ctx, tenant_id, "fork-reader").await;
        let policy = fixtures::create_policy(
            &request,
            &format!("Bearer {root}"),
            "get-schema-fork",
            &fixtures::policy_document(
                "Allow",
                &[&Action::GetSchemaFork.qualified()],
                &["*".to_owned()],
            ),
        )
        .await;
        request
            .put(&format!("/api/users/{}/policies/{policy}", reader.id))
            .add_header("Authorization", format!("Bearer {root}"))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let reader = fixtures::issue_tenant_key(&ctx, tenant_id, reader.id).await;
        let reader = format!("Bearer {reader}");
        let path = format!("/api/schema-forks/{fork_id}");
        request
            .get(&path)
            .add_header("Authorization", &reader)
            .await
            .assert_status_ok();
        request
            .patch(&path)
            .add_header("Authorization", &reader)
            .json(&serde_json::json!({"definition": fork["definition"]}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        request
            .delete(&path)
            .add_header("Authorization", &reader)
            .await
            .assert_status(StatusCode::FORBIDDEN);

        let listed = request
            .get("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(listed.status_code(), StatusCode::OK);
        let listed: serde_json::Value = listed.json();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["fork_id"], fork["fork_id"]);

        let fetched = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(fetched.status_code(), StatusCode::OK);
        assert_eq!(
            fetched.json::<serde_json::Value>()["definition"],
            fork["definition"]
        );

        let duplicate = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace_id,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        assert_eq!(duplicate.status_code(), StatusCode::CONFLICT);

        let local = request
            .patch(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "definition": fork["definition"],
                "expected_fork_schema_version": fork["fork_schema_version"]
            }))
            .await;
        assert_eq!(local.status_code(), StatusCode::OK, "{}", local.text());
        let local: serde_json::Value = local.json();
        assert_eq!(local["customized"], true);
        let local_updated_at =
            chrono::DateTime::parse_from_rfc3339(local["updated_at"].as_str().unwrap()).unwrap();
        let original_updated_at =
            chrono::DateTime::parse_from_rfc3339(fork["updated_at"].as_str().unwrap()).unwrap();
        assert!(
            local_updated_at >= original_updated_at,
            "local customization must not move updated_at backwards"
        );

        let mut renamed_definition = local["definition"].clone();
        renamed_definition["name"] = serde_json::json!("renamed-fork");
        let history_before_rename = workspace_schema_fork_heads::Entity::find()
            .filter(
                workspace_schema_fork_heads::Column::ForkId.eq(fork_id.parse::<Uuid>().unwrap()),
            )
            .count(&ctx.db)
            .await
            .unwrap();
        let renamed = request
            .patch(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "definition": renamed_definition,
                "expected_fork_schema_version": local["fork_schema_version"]
            }))
            .await;
        assert_eq!(renamed.status_code(), StatusCode::OK, "{}", renamed.text());
        assert_eq!(
            renamed.json::<serde_json::Value>()["definition"]["name"],
            "renamed-fork"
        );
        let fork_after_rename = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(fork_after_rename.status_code(), StatusCode::OK);
        let fork_after_rename: serde_json::Value = fork_after_rename.json();
        assert_eq!(fork_after_rename["fork_schema_id"], local["fork_schema_id"]);
        assert_ne!(
            fork_after_rename["fork_schema_version"],
            local["fork_schema_version"]
        );
        assert_eq!(
            workspace_schema_fork_heads::Entity::find()
                .filter(
                    workspace_schema_fork_heads::Column::ForkId
                        .eq(fork_id.parse::<Uuid>().unwrap()),
                )
                .count(&ctx.db)
                .await
                .unwrap(),
            history_before_rename + 1
        );

        let stale = request
            .patch(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "definition": local["definition"],
                "expected_fork_schema_version": original_head_version
            }))
            .await;
        assert_eq!(stale.status_code(), StatusCode::CONFLICT);

        let source_v2 = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {source_key}"))
            .add_header("x-workspace-id", source_workspace_id.to_string())
            .json(&fixtures::task_management())
            .await;
        assert_eq!(
            source_v2.status_code(),
            StatusCode::CREATED,
            "{}",
            source_v2.text()
        );
        let source_v2: serde_json::Value = source_v2.json();
        let source_v2_id = source_v2["schema"]["schema_id"].as_str().unwrap();

        let before_follow_get = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(before_follow_get.status_code(), StatusCode::OK);
        assert_eq!(
            before_follow_get.json::<serde_json::Value>()["upstream_version"],
            source_v2["schema"]["version"]
        );
        let before_follow_list = request
            .get("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(before_follow_list.status_code(), StatusCode::OK);
        assert_eq!(
            before_follow_list.json::<serde_json::Value>()[0]["upstream_version"],
            source_v2["schema"]["version"]
        );

        let follow = request
            .post(&format!("/api/schema-forks/{fork_id}/follow"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "expected_fork_schema_version": fork_after_rename["fork_schema_version"],
                "expected_source_schema_version": source_v2["schema"]["version"]
            }))
            .await;
        assert_eq!(follow.status_code(), StatusCode::CONFLICT);

        let followed = request
            .post(&format!("/api/schema-forks/{fork_id}/follow"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "force": true,
                "expected_fork_schema_version": fork_after_rename["fork_schema_version"],
                "expected_source_schema_version": source_v2["schema"]["version"]
            }))
            .await;
        assert_eq!(
            followed.status_code(),
            StatusCode::OK,
            "{}",
            followed.text()
        );
        let followed: serde_json::Value = followed.json();
        assert_eq!(followed["customized"], false);
        assert_eq!(followed["source_schema_id"], source_v2_id);
        assert_eq!(followed["definition"], source_v2["schema"]["definition"]);
        let after_follow_get = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(after_follow_get.status_code(), StatusCode::OK);
        assert!(after_follow_get.json::<serde_json::Value>()["upstream_version"].is_null());
        let after_follow_list = request
            .get("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {read_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(after_follow_list.status_code(), StatusCode::OK);
        assert!(after_follow_list.json::<serde_json::Value>()[0]["upstream_version"].is_null());
        let current_head_id: Uuid =
            serde_json::from_value(followed["fork_schema_id"].clone()).unwrap();
        let current_head_version =
            i32::try_from(followed["fork_schema_version"].as_i64().unwrap()).unwrap();
        let old_reference =
            insert_reference(&ctx, target.id, original_head_id, original_head_version).await;
        let delete_old_referenced = request
            .delete(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(delete_old_referenced.status_code(), StatusCode::CONFLICT);
        yorishiro::models::entity_entities::delete(&ctx.db, target.id, old_reference)
            .await
            .unwrap();

        let current_reference =
            insert_reference(&ctx, target.id, current_head_id, current_head_version).await;
        let delete_current_referenced = request
            .delete(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(
            delete_current_referenced.status_code(),
            StatusCode::CONFLICT
        );
        yorishiro::models::entity_entities::delete(&ctx.db, target.id, current_reference)
            .await
            .unwrap();

        let deleted = request
            .delete(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(deleted.status_code(), StatusCode::NO_CONTENT);

        let missing = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(
            workspace_schema_fork_heads::Entity::find()
                .filter(
                    workspace_schema_fork_heads::Column::ForkId
                        .eq(fixtures::uuid(&fork["fork_id"]))
                )
                .count(&ctx.db)
                .await
                .unwrap(),
            0
        );
        for (head_id, version) in [
            (original_head_id, original_head_version),
            (current_head_id, current_head_version),
        ] {
            let preserved = request
                .get(&format!(
                    "/api/schemas/{original_head_id}/versions/{version}"
                ))
                .add_header("Authorization", format!("Bearer {target_key}"))
                .add_header("x-workspace-id", target.id.to_string())
                .await;
            assert_eq!(
                preserved.status_code(),
                StatusCode::OK,
                "{}",
                preserved.text()
            );
            assert_eq!(
                preserved.json::<serde_json::Value>()["schema_id"],
                head_id.to_string()
            );
        }
        request
            .delete(&format!(
                "/api/schemas/{current_head_id}/versions/{current_head_version}"
            ))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let recreated = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace_id,
                "source_schema_id": source_v2_id,
                "source_schema_version": source_v2["schema"]["version"]
            }))
            .await;
        recreated.assert_status(StatusCode::CREATED);
        let recreated: serde_json::Value = recreated.json();
        assert_eq!(recreated["fork_schema_id"], current_head_id.to_string());
        assert_eq!(recreated["fork_schema_version"], current_head_version + 1);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "two tenant fixtures exercise the same fork through each HTTP path to verify RLS isolation"
)]
async fn schema_fork_http_routes_use_rls_for_cross_tenant_isolation() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let TestTenant {
            tenant_id: tenant_a,
            workspace_id: source_workspace,
            owner_id: owner_a,
            api_key: source_key,
        } = TestTenant::create(
            &request,
            &ctx,
            TenantArgs {
                tenant_name: "fork-http-tenant-a".into(),
                owner_email: fixtures::unique_email("fork-http-a"),
                ..Default::default()
            },
        )
        .await;
        let source_response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {source_key}"))
            .add_header("x-workspace-id", source_workspace.to_string())
            .json(&fixtures::task_management())
            .await;
        assert_eq!(source_response.status_code(), StatusCode::CREATED);
        let source: serde_json::Value = source_response.json();
        let source_schema_id = source["schema"]["schema_id"].as_str().unwrap();
        let target = fixtures::create_workspace(&ctx, tenant_a, "fork-http-target").await;
        let target_key = fixtures::issue_access_key(&ctx, target.id, owner_a).await;
        let created = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        assert_eq!(
            created.status_code(),
            StatusCode::CREATED,
            "{}",
            created.text()
        );
        let fork: serde_json::Value = created.json();
        let fork_id = fork["fork_id"].as_str().unwrap();

        let TestTenant {
            workspace_id: workspace_b,
            owner_id: owner_b,
            ..
        } = TestTenant::create(
            &request,
            &ctx,
            TenantArgs {
                tenant_name: "fork-http-tenant-b".into(),
                workspace_name: "fork-http-b".into(),
                owner_email: fixtures::unique_email("fork-http-b"),
                ..Default::default()
            },
        )
        .await;
        let read_b = fixtures::issue_access_key(&ctx, workspace_b, owner_b).await;
        let schema_b = fixtures::issue_access_key(&ctx, workspace_b, owner_b).await;

        let list_b = request
            .get("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {read_b}"))
            .add_header("x-workspace-id", workspace_b.to_string())
            .await;
        assert_eq!(list_b.status_code(), StatusCode::OK);
        assert_eq!(list_b.json::<serde_json::Value>(), serde_json::json!([]));

        let get_b = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {read_b}"))
            .add_header("x-workspace-id", workspace_b.to_string())
            .await;
        assert_eq!(get_b.status_code(), StatusCode::NOT_FOUND);

        let create_cross_tenant = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {schema_b}"))
            .add_header("x-workspace-id", workspace_b.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        assert_eq!(create_cross_tenant.status_code(), StatusCode::NOT_FOUND);

        let update_cross_tenant = request
            .post(&format!("/api/schema-forks/{fork_id}/follow"))
            .add_header("Authorization", format!("Bearer {schema_b}"))
            .add_header("x-workspace-id", workspace_b.to_string())
            .json(&serde_json::json!({}))
            .await;
        assert_eq!(update_cross_tenant.status_code(), StatusCode::NOT_FOUND);

        let delete_cross_tenant = request
            .delete(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {schema_b}"))
            .add_header("x-workspace-id", workspace_b.to_string())
            .await;
        assert_eq!(delete_cross_tenant.status_code(), StatusCode::NOT_FOUND);

        let still_there = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        assert_eq!(still_there.status_code(), StatusCode::OK);
    })
    .await;
}

#[tokio::test]
async fn schema_forks_reject_transitive_workspace_cycles() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let TestTenant {
            tenant_id,
            workspace_id: workspace_a,
            owner_id,
            api_key: key_a,
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let workspace_b = fixtures::create_workspace(&ctx, tenant_id, "workspace-b").await;
        let workspace_c = fixtures::create_workspace(&ctx, tenant_id, "workspace-c").await;
        let key_b = fixtures::issue_access_key(&ctx, workspace_b.id, owner_id).await;
        let key_c = fixtures::issue_access_key(&ctx, workspace_c.id, owner_id).await;

        let mut schemas = Vec::new();
        for (key, workspace) in [
            (&key_a, workspace_a),
            (&key_b, workspace_b.id),
            (&key_c, workspace_c.id),
        ] {
            let response = request
                .post("/api/schemas")
                .add_header("Authorization", format!("Bearer {key}"))
                .add_header("x-workspace-id", workspace.to_string())
                .json(&fixtures::task_management())
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::CREATED,
                "{}",
                response.text()
            );
            let body: serde_json::Value = response.json();
            schemas.push(fixtures::uuid(&body["schema"]["schema_id"]));
        }

        let b_follows_a = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {key_b}"))
            .add_header("x-workspace-id", workspace_b.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": workspace_a,
                "source_schema_id": schemas[0], "source_schema_version": 1
            }))
            .await;
        assert_eq!(
            b_follows_a.status_code(),
            StatusCode::CREATED,
            "{}",
            b_follows_a.text()
        );

        let c_follows_b = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {key_c}"))
            .add_header("x-workspace-id", workspace_c.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": workspace_b.id,
                "source_schema_id": schemas[1], "source_schema_version": 1
            }))
            .await;
        assert_eq!(
            c_follows_b.status_code(),
            StatusCode::CREATED,
            "{}",
            c_follows_b.text()
        );

        let cycle = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {key_a}"))
            .add_header("x-workspace-id", workspace_a.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": workspace_c.id,
                "source_schema_id": schemas[2], "source_schema_version": 1
            }))
            .await;
        assert_eq!(
            cycle.status_code(),
            StatusCode::CONFLICT,
            "{}",
            cycle.text()
        );
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "both direct write attempts use the same scoped tenant and foreign fork to verify isolation and schema integrity"
)]
async fn schema_fork_rls_and_integrity_reject_cross_tenant_rows() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let TestTenant {
            tenant_id: tenant_a,
            workspace_id: source_workspace,
            owner_id: owner_a,
            api_key: source_key,
        } = TestTenant::create(
            &request,
            &ctx,
            TenantArgs {
                tenant_name: "tenant-a".into(),
                owner_email: fixtures::unique_email("owner-a"),
                ..Default::default()
            },
        )
        .await;
        let source_response = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {source_key}"))
            .add_header("x-workspace-id", source_workspace.to_string())
            .json(&fixtures::task_management())
            .await;
        let source: serde_json::Value = source_response.json();
        let source_schema_id = source["schema"]["schema_id"].as_str().unwrap();
        let target = fixtures::create_workspace(&ctx, tenant_a, "target-a").await;
        let target_key = fixtures::issue_access_key(&ctx, target.id, owner_a).await;
        let created = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        assert_eq!(
            created.status_code(),
            StatusCode::CREATED,
            "{}",
            created.text()
        );
        let fork: serde_json::Value = created.json();
        let fork_id = fixtures::uuid(&fork["fork_id"]);

        let TestTenant {
            tenant_id: tenant_b,
            workspace_id: workspace_b,
            ..
        } = TestTenant::create(
            &request,
            &ctx,
            TenantArgs {
                tenant_name: "tenant-b".into(),
                workspace_name: "workspace-b".into(),
                owner_email: fixtures::unique_email("owner-b"),
                ..Default::default()
            },
        )
        .await;
        let db = ctx.shared_store.get::<yorishiro::db::DbHandle>().unwrap();

        let tenant_b_txn = db
            .tenant
            .begin_for_workspace(tenant_b, workspace_b)
            .await
            .unwrap();
        assert!(
            workspace_schema_forks::Entity::find_by_id(fork_id)
                .one(&tenant_b_txn)
                .await
                .unwrap()
                .is_none()
        );
        tenant_b_txn.rollback().await.unwrap();

        let target_txn = db
            .tenant
            .begin_for_workspace(tenant_a, target.id)
            .await
            .unwrap();
        // Direct write (b): proves RLS rejects a cross-tenant update.
        let update = workspace_schema_forks::Entity::update_many()
            .col_expr(
                workspace_schema_forks::Column::TenantId,
                sea_orm::sea_query::Expr::value(tenant_b),
            )
            .filter(workspace_schema_forks::Column::Id.eq(fork_id))
            .exec(&target_txn)
            .await;
        assert!(update.is_err(), "cross-tenant UPDATE must be rejected");
        target_txn.rollback().await.unwrap();

        let original = workspace_schema_forks::Entity::find_by_id(fork_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let insert_txn = db
            .tenant
            .begin_for_workspace(tenant_a, target.id)
            .await
            .unwrap();
        // Direct write (b): proves RLS rejects a cross-tenant insert.
        let insert = workspace_schema_forks::ActiveModel {
            tenant_id: ActiveValue::Set(tenant_b),
            workspace_id: ActiveValue::Set(target.id),
            source_workspace_id: ActiveValue::Set(original.source_workspace_id),
            source_schema_body_id: ActiveValue::Set(original.source_schema_body_id),
            source_schema_version: ActiveValue::Set(original.source_schema_version),
            source_schema_name: ActiveValue::Set(original.source_schema_name),
            fork_schema_body_id: ActiveValue::Set(original.fork_schema_body_id),
            fork_schema_version: ActiveValue::Set(original.fork_schema_version),
            customized: ActiveValue::Set(false),
            ..Default::default()
        }
        .insert(&insert_txn)
        .await;
        assert!(insert.is_err(), "cross-tenant INSERT must be rejected");
        insert_txn.rollback().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_fork_needs_permission_to_read_the_source_schema() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let TestTenant {
            tenant_id,
            workspace_id: source_workspace_id,
            owner_id,
            api_key: source_key,
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let schema: serde_json::Value = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {source_key}"))
            .add_header("x-workspace-id", source_workspace_id.to_string())
            .json(&fixtures::task_management())
            .await
            .json();
        let source_schema_id = schema["schema"]["schema_id"].as_str().unwrap().to_owned();
        let target = fixtures::create_workspace(&ctx, tenant_id, "target").await;
        let root = fixtures::issue_tenant_key(&ctx, tenant_id, owner_id).await;
        let root_auth = format!("Bearer {root}");

        let member = fixtures::create_member(&request, &ctx, tenant_id, "forker").await;
        let grant = async |name: &str, action: &str, workspace_id: Uuid| {
            let policy = request
                .post("/api/policies")
                .add_header("Authorization", &root_auth)
                .json(&serde_json::json!({
                    "name": name,
                    "document": fixtures::policy_document(
                        "Allow",
                        &[action],
                        &[format!("yrn:workspace:{tenant_id}:{workspace_id}")],
                    ),
                }))
                .await;
            policy.assert_status(StatusCode::CREATED);
            let policy_id = policy.json::<serde_json::Value>()["policy_id"]
                .as_str()
                .unwrap()
                .to_owned();
            request
                .put(&format!("/api/users/{}/policies/{policy_id}", member.id))
                .add_header("Authorization", &root_auth)
                .await
                .assert_status(StatusCode::NO_CONTENT);
        };
        grant("fork-into-target", "schema:CreateSchemaFork", target.id).await;
        let member_key = fixtures::issue_access_key(&ctx, target.id, member.id).await;
        let fork = async || {
            request
                .post("/api/schema-forks")
                .add_header("Authorization", format!("Bearer {member_key}"))
                .add_header("x-workspace-id", target.id.to_string())
                .json(&serde_json::json!({
                    "source_workspace_id": source_workspace_id,
                    "source_schema_id": source_schema_id, "source_schema_version": 1,
                }))
                .await
        };
        // The source workspace is named in the body, not selected, so a denial reads as not found.
        fork().await.assert_status(StatusCode::NOT_FOUND);
        grant("read-source", "schema:GetSchema", source_workspace_id).await;
        fork().await.assert_status(StatusCode::CREATED);
    })
    .await;
}

/// A fork follows its source's schema by workspace, so it keeps following when the source's definition takes a new name.
#[tokio::test]
async fn a_fork_follows_a_source_whose_schema_was_renamed() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let TestTenant {
            tenant_id,
            workspace_id: source_workspace_id,
            owner_id,
            api_key: source_key,
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let source_auth = format!("Bearer {source_key}");
        let first = request
            .post("/api/schemas")
            .add_header("Authorization", &source_auth)
            .add_header("x-workspace-id", source_workspace_id.to_string())
            .json(&fixtures::note_schema("before", false))
            .await;
        first.assert_status(StatusCode::CREATED);
        let source_schema_id = first.json::<serde_json::Value>()["schema"]["schema_id"].clone();

        let target = fixtures::create_workspace(&ctx, tenant_id, "target").await;
        let target_key = fixtures::issue_access_key(&ctx, target.id, owner_id).await;
        let target_auth = format!("Bearer {target_key}");
        let fork = request
            .post("/api/schema-forks")
            .add_header("Authorization", &target_auth)
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": source_workspace_id,
                "source_schema_id": source_schema_id, "source_schema_version": 1
            }))
            .await;
        fork.assert_status(StatusCode::CREATED);
        let fork_id = fork.json::<serde_json::Value>()["fork_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let mut renamed = fixtures::note_schema("after", false);
        renamed["entity_types"]["note"]["fields"]["extra"] = serde_json::json!({"type": "string"});
        request
            .post("/api/schemas")
            .add_header("Authorization", &source_auth)
            .add_header("x-workspace-id", source_workspace_id.to_string())
            .json(&renamed)
            .await
            .assert_status(StatusCode::CREATED);

        let listed = request
            .get(&format!("/api/schema-forks/{fork_id}"))
            .add_header("Authorization", &target_auth)
            .add_header("x-workspace-id", target.id.to_string())
            .await;
        listed.assert_status_ok();
        assert_eq!(listed.json::<serde_json::Value>()["upstream_version"], 2);

        let followed = request
            .post(&format!("/api/schema-forks/{fork_id}/follow"))
            .add_header("Authorization", &target_auth)
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({}))
            .await;
        assert_eq!(
            followed.status_code(),
            StatusCode::OK,
            "{}",
            followed.text()
        );
        let followed = followed.json::<serde_json::Value>();
        assert_eq!(followed["source_schema_name"], "after");
        assert_eq!(followed["definition"]["name"], "after");
        assert_eq!(followed["upstream_version"], serde_json::Value::Null);
    })
    .await;
}

#[tokio::test]
async fn schema_fork_tools_match_rest_and_enforce_workspace_scope() {
    use crate::controllers::mcp::{initialize, tool_result_json};
    use crate::requests::fixtures::issue_access_key;
    use serde_json::{Value, json};
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_admin_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let session = initialize(&request, &tenant.api_key).await;
        let source = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&fixtures::task_management()).await;
        source.assert_status(StatusCode::CREATED);
        let source: Value = source.json();
        let target = request.post("/api/workspaces").add_header("Authorization", format!("Bearer {tenant_admin_key}")).json(&json!({"resource_tags":{"Name":"fork target"}})).await;
        target.assert_status(StatusCode::CREATED);
        let target: Value = target.json();
        let workspace_id = fixtures::uuid(&target["workspace_id"]);
        let key = issue_access_key(&ctx, workspace_id, tenant.owner_id).await;
        let read_key = issue_access_key(&ctx, workspace_id, fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await).await;
        let input = json!({"workspace_id":workspace_id,"source_workspace_id":tenant.workspace_id,"source_schema_id":source["schema"]["schema_id"],"source_schema_version":1});
        let denied = crate::controllers::mcp::call_tool(&request, &session, &read_key, "create_schema_fork", input.clone()).await;
        assert_eq!(denied["result"]["isError"], true);
        let created = crate::controllers::mcp::call_tool(&request, &session, &key, "create_schema_fork", input.clone()).await;
        let fork = tool_result_json(&created);
        let id = fork["fork_id"].as_str().unwrap();
        let rest = request.get(&format!("/api/schema-forks/{id}")).add_header("Authorization", format!("Bearer {key}")).add_header("x-workspace-id", workspace_id.to_string()).await;
        rest.assert_status_ok();
        assert_eq!(fork, rest.json::<Value>());
        let listed = crate::controllers::mcp::call_tool(&request, &session, &read_key, "list_schema_forks", serde_json::json!({"workspace_id":workspace_id})).await;
        assert_eq!(tool_result_json(&listed), json!([fork.clone()]));
        let stale = crate::controllers::mcp::call_tool(&request, &session, &key, "update_schema_fork", serde_json::json!({"workspace_id":workspace_id,"fork_id":id,"definition":fork["definition"],"expected_fork_schema_version":99})).await;
        assert_eq!(stale["result"]["isError"], true);
        let updated = crate::controllers::mcp::call_tool(&request, &session, &key, "update_schema_fork", serde_json::json!({"workspace_id":workspace_id,"fork_id":id,"definition":fork["definition"],"expected_fork_schema_version":fork["fork_schema_version"]})).await;
        assert_eq!(tool_result_json(&updated)["fork_id"], fork["fork_id"]);
        let denied = crate::controllers::mcp::call_tool(&request, &session, &read_key, "delete_schema_fork", serde_json::json!({"workspace_id":workspace_id,"fork_id":id})).await;
        assert_eq!(denied["result"]["isError"], true);
        let deleted = crate::controllers::mcp::call_tool(&request, &session, &key, "delete_schema_fork", serde_json::json!({"workspace_id":workspace_id,"fork_id":id})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        request.get(&format!("/api/schema-forks/{id}")).add_header("Authorization", format!("Bearer {key}")).add_header("x-workspace-id", workspace_id.to_string()).await.assert_status(StatusCode::NOT_FOUND);
        request.get(&format!("/api/schemas/{}", source["schema"]["schema_id"].as_str().unwrap())).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status_ok();
    }).await;
}

/// `PostgreSQL` grants advisory lock waiters in order, so a revocation queued behind the fork check lands before the session's check.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fork, one editor and the lock ordering that revokes between the two checks"
)]
async fn a_write_revoked_mid_request_is_refused_not_hidden() {
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        use sea_orm::{ConnectionTrait, TransactionTrait};
        use yorishiro::models::_entities::iam_user_policy_attachments as attachments;

        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let root = format!("Bearer {root}");
        let owner = format!("Bearer {}", tenant.api_key);
        let source = request
            .post("/api/schemas")
            .add_header("Authorization", &owner)
            .json(&fixtures::task_management())
            .await;
        source.assert_status(StatusCode::CREATED);
        let source: serde_json::Value = source.json();
        let target = fixtures::create_workspace(&ctx, tenant.tenant_id, "target").await;
        let target_key = fixtures::issue_access_key(&ctx, target.id, tenant.owner_id).await;
        let fork = request
            .post("/api/schema-forks")
            .add_header("Authorization", format!("Bearer {target_key}"))
            .add_header("x-workspace-id", target.id.to_string())
            .json(&serde_json::json!({
                "source_workspace_id": tenant.workspace_id,
                "source_schema_id": source["schema"]["schema_id"], "source_schema_version": 1
            }))
            .await;
        fork.assert_status(StatusCode::CREATED);
        let fork: serde_json::Value = fork.json();
        let path = format!("/api/schema-forks/{}", fork["fork_id"].as_str().unwrap());

        let user = fixtures::create_member(&request, &ctx, tenant.tenant_id, "editor").await;
        let attach = async |name: &str, action: Action| {
            let policy = fixtures::create_policy(
                &request,
                &root,
                name,
                &fixtures::policy_document("Allow", &[&action.qualified()], &["*".to_owned()]),
            )
            .await;
            request
                .put(&format!("/api/users/{}/policies/{policy}", user.id))
                .add_header("Authorization", &root)
                .await
                .assert_status(StatusCode::NO_CONTENT);
            fixtures::uuid(&serde_json::json!(policy))
        };
        attach("read-fork", Action::GetSchemaFork).await;
        let delete = attach("delete-fork", Action::DeleteSchemaFork).await;
        let editor = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, user.id).await;

        let gate = ctx.db.begin().await.unwrap();
        yorishiro::db::lock_tenant_membership(&gate, tenant.tenant_id)
            .await
            .unwrap();
        let waiting = async |count: i64| {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    let row = ctx
                        .db
                        .query_one_raw(sea_orm::Statement::from_string(
                            sea_orm::DbBackend::Postgres,
                            "SELECT count(*) AS waiting FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                        ))
                        .await
                        .unwrap()
                        .unwrap();
                    if row.try_get::<i64>("", "waiting").unwrap() == count {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("lock waiters");
        };
        let call = request
            .delete(&path)
            .add_header("Authorization", format!("Bearer {editor}"));
        let revoke = async {
            waiting(1).await;
            let writer = ctx.db.begin().await.unwrap();
            tokio::join!(
                async {
                    yorishiro::db::lock_tenant_membership(&writer, tenant.tenant_id)
                        .await
                        .unwrap();
                    attachments::Entity::delete_many()
                        .filter(attachments::Column::PolicyId.eq(delete))
                        .exec(&writer)
                        .await
                        .unwrap();
                    writer.commit().await.unwrap();
                },
                async {
                    waiting(2).await;
                    gate.commit().await.unwrap();
                }
            );
        };
        let (response, ()) = tokio::join!(async { call.await }, revoke);
        response.assert_status(StatusCode::FORBIDDEN);
    })
    .await;
}
