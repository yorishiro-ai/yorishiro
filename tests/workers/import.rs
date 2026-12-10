use uuid::Uuid;

use crate::requests::boot_request;
use crate::requests::jobs::finish_job;

#[tokio::test]
async fn queued_import_rechecks_revoked_credentials_before_writing() {
    queued_import_rechecks_inactive_credentials(false).await;
}

#[tokio::test]
async fn queued_import_rechecks_expired_credentials_before_writing() {
    queued_import_rechecks_inactive_credentials(true).await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn queued_import_rechecks_inactive_credentials(expired: bool) {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::{access_keys, schema_schemas};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let key = crate::requests::fixtures::create_key(
            &ctx.db,
            tenant.workspace_id,
            Some(tenant.owner_id),
        )
        .await
        .unwrap();
        let jsonl = json!({"kind":"schema", "record":{
            "id": Uuid::new_v4(), "tenant_id":tenant.tenant_id, "workspace_id":tenant.workspace_id,
            "name":"revoked-import", "version":1,
            "definition":{"name":"revoked-import","entity_types":{},"relation_types":{}},
            "status":"active", "origin_template_id":null, "origin_status":"detached",
            "origin_snapshot":null, "origin_updated_at":null, "created_at":chrono::Utc::now()
        }})
        .to_string();
        let response = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .text(jsonl)
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::ACCEPTED,
            "{}",
            response.text()
        );
        let id = response.json::<serde_json::Value>()["import_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        if expired {
            use sea_orm::{ActiveModelTrait, ActiveValue::Set};
            // Direct write (c): the key must expire between the request and the job finishing, which issuance cannot produce.
            access_keys::ActiveModel {
                id: Set(key.id),
                expires_at: Set(Some(
                    (chrono::Utc::now() - chrono::Duration::seconds(1)).fixed_offset(),
                )),
                ..Default::default()
            }
            .update(&ctx.db)
            .await
            .unwrap();
        } else {
            crate::requests::fixtures::revoke_key(&ctx, key.id).await;
        }
        finish_job(
            &ctx,
            id,
            "failed",
            Some((&request, &tenant.api_key, &format!("/api/import-jobs/{id}"))),
        )
        .await;
        assert!(
            schema_schemas::get_workspace_schema(&ctx.db, tenant.workspace_id)
                .await
                .is_err()
        );
    })
    .await;
}

#[tokio::test]
async fn queued_import_rechecks_iam_policies_before_writing() {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::schema_schemas;

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let member = crate::requests::fixtures::create_member(&request, &ctx, tenant.tenant_id, "queued-workspace").await;
        let key = crate::requests::fixtures::create_key(
            &ctx.db,
            tenant.workspace_id,
            Some(member.id),
        )
        .await
        .unwrap();
        let jsonl = json!({"kind":"schema", "record":{
            "id":Uuid::new_v4(), "tenant_id":tenant.tenant_id, "workspace_id":tenant.workspace_id,
            "name":"grant-revoked-import", "version":1,
            "definition":{"name":"grant-revoked-import","entity_types":{},"relation_types":{}},
            "status":"active", "origin_template_id":null,"origin_status":"detached",
            "origin_snapshot":null,"origin_updated_at":null,"created_at":chrono::Utc::now()
        }})
        .to_string();
        let iam_key = crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let document = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["workspace:CreateImportJob"],
            "Resource":[format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id)]}]});
        let policy = request.post("/api/policies")
            .add_header("Authorization", format!("Bearer {iam_key}"))
            .json(&json!({"name":"queued-import","document":document})).await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"].as_str().unwrap().to_owned();
        let attachment = format!("/api/users/{}/policies/{policy_id}", member.id);
        let session = crate::controllers::mcp::initialize(&request).await;
        for explicit_deny in [false, true] {
            request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                .await.assert_status(StatusCode::NO_CONTENT);
            let id: Uuid = if explicit_deny {
                let queued = crate::controllers::mcp::call_tool(&request, &session, &key.plaintext,
                    "create_import_job", json!({"jsonl":jsonl})).await;
                assert_ne!(queued["result"]["isError"], true, "{queued}");
                let queued: serde_json::Value = serde_json::from_str(queued["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
                queued["import_job_id"].as_str().unwrap().parse().unwrap()
            } else {
                let queued = request.post("/api/import-jobs")
                    .add_header("Authorization", format!("Bearer {}", key.plaintext))
                    .text(jsonl.clone()).await;
                queued.assert_status(StatusCode::ACCEPTED);
                queued.json::<serde_json::Value>()["import_job_id"].as_str().unwrap().parse().unwrap()
            };
            if explicit_deny {
                let mut deny = document.clone();
                deny["Statement"][0]["Effect"] = json!("Deny");
                crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &deny).await;
            }
            request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                .await.assert_status(StatusCode::NO_CONTENT);
            if explicit_deny {
                request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
            finish_job(&ctx, id, "failed", Some((&request, &tenant.api_key, &format!("/api/import-jobs/{id}")))).await;
            assert!(schema_schemas::get_workspace_schema(&ctx.db, tenant.workspace_id).await.is_err());
        }
    }).await;
}

#[tokio::test]
async fn failed_import_reports_the_line_but_not_the_rejected_value() {
    use axum::http::StatusCode;

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let key = crate::requests::fixtures::create_key(
            &ctx.db,
            tenant.workspace_id,
            Some(tenant.owner_id),
        )
        .await
        .unwrap();
        let queued = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .text("{\"kind\":\"entity\",\"record\":{\"id\":\"secret-value-xyz\"}}")
            .await;
        queued.assert_status(StatusCode::ACCEPTED);
        let id: Uuid = queued.json::<serde_json::Value>()["import_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let path = format!("/api/import-jobs/{id}");
        finish_job(&ctx, id, "failed", Some((&request, &key.plaintext, &path))).await;
        let status = request
            .get(&path)
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .await
            .json::<serde_json::Value>();
        let error = status["error"].as_str().unwrap();
        assert!(error.starts_with("Import line 1 is invalid"), "{error}");
        assert!(!error.contains("secret-value-xyz"), "{error}");
    })
    .await;
}
