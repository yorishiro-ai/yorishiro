use axum::http::StatusCode;
use sea_orm::{ActiveModelTrait, ActiveValue::Set};
use serde_json::json;
use uuid::Uuid;
use yorishiro::{
    App,
    models::_entities::{entity_snapshots, workspace_schema_fork_heads, workspace_schema_forks},
};

use super::create_schema_version;
use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

#[tokio::test]
async fn deleting_the_latest_archived_schema_version_does_not_reuse_its_number() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let definition =
            json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let create = async || {
            let response = request
                .post("/api/schemas")
                .add_header("Authorization", &auth)
                .json(&definition)
                .await;
            response.assert_status(StatusCode::CREATED);
            response.json::<serde_json::Value>()["schema"].clone()
        };
        let first = create().await;
        let schema_id = first["schema_id"].as_str().unwrap();
        let path = format!("/api/schemas/{schema_id}/versions");
        assert_eq!(first["version"], 1);
        assert_eq!(create().await["version"], 2);

        request
            .post(&format!("{path}/2/archive"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::OK);
        request
            .delete(&format!("{path}/2"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let third = create().await;
        assert_eq!(third["version"], 3);
        assert_eq!(third["schema_id"], schema_id);
        request
            .get(&format!("{path}/2"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn archived_schema_deletion_names_every_history_reference() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let definition = json!({"name":"history-blockers", "entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let mut versions = Vec::new();
        for _ in 0..7 {
            versions.push(create_schema_version(&request, &tenant.api_key, &definition).await.parse::<Uuid>().unwrap());
        }
        // Direct writes below (a): snapshots and forks need a job or the enterprise fork operation, and each must reference a chosen archived version.
        entity_snapshots::ActiveModel {
            id: Set(Uuid::now_v7()), job_id: Set(Uuid::now_v7()), workspace_id: Set(tenant.workspace_id),
            entity_id: Set(Uuid::now_v7()), schema_id: Set(Some(versions[0])), schema_version: Set(2), data: Set(json!({"title":"retained"})),
            ..Default::default()
        }.insert(&ctx.db).await.unwrap();
        let fork = workspace_schema_forks::ActiveModel {
            id: Set(Uuid::now_v7()), tenant_id: Set(tenant.tenant_id), workspace_id: Set(tenant.workspace_id),
            source_workspace_id: Set(tenant.workspace_id), source_schema_body_id: Set(versions[0]),
            source_schema_version: Set(4), source_schema_name: Set("history-blockers".into()),
            fork_schema_body_id: Set(versions[0]), fork_schema_version: Set(5), customized: Set(false), ..Default::default()
        }.insert(&ctx.db).await.unwrap();
        workspace_schema_fork_heads::ActiveModel {
            id: Set(Uuid::now_v7()), tenant_id: Set(tenant.tenant_id), workspace_id: Set(tenant.workspace_id),
            fork_id: Set(fork.id), schema_body_id: Set(versions[0]), schema_version: Set(6), ..Default::default()
        }.insert(&ctx.db).await.unwrap();
        request.delete(&format!("/api/schemas/{}/versions/1", versions[0]))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await
            .assert_status(StatusCode::NO_CONTENT);
        let body = request.delete(&format!("/api/schemas/{}?all_versions=true", versions[0]))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        body.assert_status(StatusCode::CONFLICT);
        assert!(body.text().contains("entity snapshots"), "{}", body.text());
        for (version, blocker) in [(1,"entity snapshots"), (3,"schema forks"), (4,"schema forks"), (5,"schema fork heads")] {
            let response = request.delete(&format!("/api/schemas/{}/versions/{}", versions[0], version + 1))
                .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
            response.assert_status(StatusCode::CONFLICT);
            assert!(response.text().contains(blocker), "missing {blocker}: {}", response.text());
            request.get(&format!("/api/schemas/{}/versions/{}", versions[0], version + 1))
                .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status(StatusCode::OK);
        }
    }).await;
}

#[tokio::test]
async fn schema_deletion_sees_incoming_forks_outside_the_selected_workspace() {
    use sea_orm::TransactionTrait;
    use yorishiro::models::{schema_schemas, tenancy};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let definition = json!({"name":"incoming-fork", "entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let source_body = create_schema_version(&request, &tenant.api_key, &definition).await.parse().unwrap();
        create_schema_version(&request, &tenant.api_key, &definition).await;
        create_schema_version(&request, &tenant.api_key, &definition).await;
        let txn = ctx.db.begin().await.unwrap();
        let destination_name = format!("incoming-fork-target-{}", Uuid::now_v7());
        let destination = tenancy::create_workspace(&txn, tenant.tenant_id, &destination_name, None).await.unwrap();
        let target = schema_schemas::create_schema(&txn, tenant.tenant_id, destination.id,
            serde_json::from_value(definition).unwrap(), schema_schemas::SchemaOrigin::Inherit).await.unwrap();
        // Direct write (a): the fork operation is enterprise-only and creates its own head schema, while this community test needs a fork pointing at `target`.
        workspace_schema_forks::ActiveModel {
            id: Set(Uuid::now_v7()), tenant_id: Set(tenant.tenant_id), workspace_id: Set(destination.id),
            source_workspace_id: Set(tenant.workspace_id), source_schema_body_id: Set(source_body),
            source_schema_version: Set(2), source_schema_name: Set("incoming-fork".into()),
            fork_schema_body_id: Set(target.0.schema_body_id.unwrap()), fork_schema_version: Set(target.0.version), customized: Set(false), ..Default::default()
        }.insert(&txn).await.unwrap();
        txn.commit().await.unwrap();
        let response = request.delete(&format!("/api/schemas/{source_body}/versions/2"))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        response.assert_status(StatusCode::CONFLICT);
        assert!(response.text().contains("schema forks"), "{}", response.text());
        assert!(!response.text().contains(&destination.id.to_string()));
        let body = request.delete(&format!("/api/schemas/{source_body}?all_versions=true"))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        body.assert_status(StatusCode::CONFLICT);
        assert!(body.text().contains("schema forks"), "{}", body.text());
        let workspace = request.delete(&format!("/api/workspaces/{}", tenant.workspace_id))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        workspace.assert_status(StatusCode::CONFLICT);
        assert!(workspace.text().contains("schema forks"), "{}", workspace.text());
        assert!(!workspace.text().contains(&destination.id.to_string()));
        request.get(&format!("/api/workspaces/{}", tenant.workspace_id))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status(StatusCode::OK);
    }).await;
}

#[tokio::test]
async fn deleting_a_schema_with_several_versions_requires_all_versions() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let definition =
            json!({"name":"many","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let id = create_schema_version(&request, &tenant.api_key, &definition).await;
        create_schema_version(&request, &tenant.api_key, &definition).await;
        request
            .delete(&format!("/api/schemas/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .get(&format!("/api/schemas/{id}/versions/1"))
            .add_header("Authorization", &auth)
            .await
            .assert_status_ok();
        request
            .delete(&format!("/api/schemas/{id}?all_versions=true"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("/api/schemas/{id}/versions/1"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}
