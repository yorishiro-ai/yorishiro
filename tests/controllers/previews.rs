//! A preview reports what a delete would do, including a refusal, and changes nothing.

use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::models::entity_entities;

use crate::requests::boot_request;
use crate::requests::fixtures::{
    TenantArgs, TestTenant, create_iam_reader, issue_member_key, issue_tenant_key,
    rest_create_workspace,
};

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one record is previewed before and after its deletion"
)]
async fn delete_previews_report_the_effect_and_change_nothing() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(
                &json!({"name": "note", "entity_types": {"note": {"fields": {
                    "title": {"type": "string"}
                }}}, "relation_types": {"links": {"source": "note", "target": "note"}}}),
            )
            .await
            .assert_status(StatusCode::CREATED);
        request
            .put(&format!(
                "/api/workspaces/{}/versioning",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type": "note", "data": {"title": "a"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let id = created.json::<Value>()["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "b"}}))
            .await
            .assert_status_ok();
        let get = |path: String| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request.get(&path).add_header("Authorization", auth).await;
                response.assert_status_ok();
                response.json::<Value>()
            }
        };

        let other = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type": "note", "data": {"title": "other"}}))
            .await
            .json::<Value>()["entity_id"]
            .clone();
        request
            .post("/api/relations")
            .add_header("Authorization", &auth)
            .json(&json!({"source_id": id, "target_id": other, "relation_type": "links"}))
            .await
            .assert_status(StatusCode::CREATED);
        let versions_before = get(format!("/api/entities/{id}/versions")).await;
        let preview = get(format!("/api/entities/{id}/deletion-preview")).await;
        assert_eq!(preview["permanent"], false, "{preview}");
        assert_eq!(preview["can_delete"], true, "{preview}");
        assert_eq!(preview["relations_removed"], 1, "{preview}");
        assert!(preview["versions_kept"].as_u64().unwrap() >= 1, "{preview}");

        let current = get(format!("/api/entities/{id}")).await;
        let live = current["version"].as_i64().unwrap();
        let refused = get(format!(
            "/api/entities/{id}/versions/{live}/deletion-preview"
        ))
        .await;
        assert_eq!(refused["can_delete"], false, "{refused}");
        assert!(refused["blocked_reason"].is_string(), "{refused}");
        assert_eq!(
            get(format!("/api/entities/{id}/versions")).await,
            versions_before
        );
        assert_eq!(
            get(format!("/api/entities/{id}")).await["data"]["title"],
            "b"
        );

        request
            .delete(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let mut versions: Vec<i64> = get(format!("/api/entities/{id}/versions"))
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["version"].as_i64().unwrap())
            .collect();
        versions.sort_unstable();
        let last = versions.pop().unwrap();
        for version in versions {
            request
                .delete(&format!("/api/entities/{id}/versions/{version}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::NO_CONTENT);
        }
        let last_preview = get(format!(
            "/api/entities/{id}/versions/{last}/deletion-preview"
        ))
        .await;
        assert_eq!(last_preview["entity_removed"], true, "{last_preview}");
        assert_eq!(last_preview["versions_remaining"], 0, "{last_preview}");
        assert_eq!(
            get(format!("/api/entities/{id}/versions"))
                .await
                .as_array()
                .unwrap()
                .len(),
            1,
            "the preview removed nothing"
        );
        request
            .get(&format!(
                "/api/migration-jobs/{}/undo-preview",
                uuid::Uuid::new_v4()
            ))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one job is previewed and then refused to callers in one workspace and in two"
)]
async fn an_undo_preview_names_what_would_be_restored_and_restores_nothing() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(
                &json!({"name": "note", "entity_types": {"note": {"fields": {
                    "title": {"type": "string"}
                }}}}),
            )
            .await
            .assert_status(StatusCode::CREATED);
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type": "note", "data": {"title": "before"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let id: uuid::Uuid = created.json::<Value>()["entity_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let job_id = uuid::Uuid::new_v4();
        entity_entities::snapshot(&ctx.db, tenant.workspace_id, id, job_id)
            .await
            .unwrap();
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "after"}}))
            .await
            .assert_status_ok();

        let preview = request
            .get(&format!("/api/migration-jobs/{job_id}/undo-preview"))
            .add_header("Authorization", &auth)
            .await;
        preview.assert_status_ok();
        let preview: Value = preview.json();
        assert_eq!(preview["would_restore"], json!([id]), "{preview}");
        assert_eq!(preview["can_undo"], true, "{preview}");
        assert_eq!(preview["keeps_later_edits"], false, "{preview}");
        let current = request
            .get(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(current["data"]["title"], "after", "nothing was restored");

        // With the workspace inferred, a refusal is named to a caller who may read the resource and hidden from one who may not.
        // A key of a tenant with one workspace has it selected, so nothing would be inferred.
        rest_create_workspace(&request, &tenant.api_key).await;
        let reader = create_iam_reader(&request, &ctx, tenant.tenant_id).await;
        let reader = issue_tenant_key(&ctx, tenant.tenant_id, reader).await;
        let member = issue_member_key(&request, &ctx, tenant.tenant_id).await;
        for (key, expected) in [
            (reader.clone(), StatusCode::FORBIDDEN),
            (member, StatusCode::NOT_FOUND),
        ] {
            let auth = format!("Bearer {key}");
            request
                .delete(&format!("/api/entities/{id}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(expected);
            request
                .post(&format!("/api/migration-jobs/{job_id}:undo"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(expected);
        }

        // The job also has a snapshot in a second workspace, so the reader may read it in several and undo it in none.
        let second = rest_create_workspace(&request, &tenant.api_key).await;
        let in_second = |path: &str| {
            request
                .post(path)
                .add_header("Authorization", &auth)
                .add_header("x-workspace-id", second.to_string())
        };
        in_second("/api/schemas")
            .json(
                &json!({"name": "note", "entity_types": {"note": {"fields": {
                    "title": {"type": "string"}
                }}}}),
            )
            .await
            .assert_status(StatusCode::CREATED);
        let other = in_second("/api/entities")
            .json(&json!({"entity_type": "note", "data": {"title": "other"}}))
            .await;
        other.assert_status(StatusCode::CREATED);
        let other = other.json::<Value>()["entity_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        entity_entities::snapshot(&ctx.db, second, other, job_id)
            .await
            .unwrap();
        let refused = request
            .post(&format!("/api/migration-jobs/{job_id}:undo"))
            .add_header("Authorization", format!("Bearer {reader}"))
            .await;
        refused.assert_status(StatusCode::FORBIDDEN);
        assert_eq!(refused.json::<Value>()["error"]["code"], "access_denied");
    })
    .await;
}
