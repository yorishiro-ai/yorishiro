#[cfg(feature = "enterprise")]
use crate::requests::boot_request;
#[cfg(feature = "enterprise")]
use crate::requests::fixtures::{TenantArgs, TestTenant};
#[cfg(feature = "enterprise")]
use axum::http::StatusCode;
#[cfg(feature = "enterprise")]
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
#[cfg(feature = "enterprise")]
use serde_json::{Value, json};
#[cfg(feature = "enterprise")]
use yorishiro::App;
#[cfg(feature = "enterprise")]
use yorishiro::models::_entities::tenant_memberships::Column as MembershipColumn;
#[cfg(feature = "enterprise")]
use yorishiro::models::_entities::tenant_retirement_events::Column;
#[cfg(feature = "enterprise")]
use yorishiro::models::_entities::{
    entity_entities, schema_schemas, template_templates, workspace_schema_fork_heads,
    workspace_schema_forks,
};
#[cfg(feature = "enterprise")]
use yorishiro::models::tenant_tenants::retirement;
#[cfg(feature = "enterprise")]
use yorishiro::models::{
    tenant_memberships, tenant_retirement_events, tenant_tenants, user_users, workspace_workspaces,
};

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn populated_tenant_cleanup_removes_schema_forks_entities_and_templates() {
    if !crate::require_postgres_backend() {
        return;
    }

    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let target = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_key = crate::requests::fixtures::issue_tenant_key(&ctx, target.tenant_id, target.owner_id).await;
        let created = request.post("/api/template-library")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&json!({"title":"retirement-notes", "definition":crate::requests::fixtures::general_notes()})).await;
        assert_eq!(created.status_code(), StatusCode::CREATED, "{}", created.text());
        let template_id: uuid::Uuid = crate::requests::fixtures::uuid(&created.json::<Value>()["template_id"]);
        let mut schemas = Vec::new();
        for tenant in [&target, &other] {
            let created = crate::requests::fixtures::create_schema(&request, &format!("Bearer {}", tenant.api_key), &crate::requests::fixtures::task_management()).await;
            schemas.push(crate::requests::fixtures::uuid(&created["schema"]["schema_id"]));
        }
        let workspace = request.post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&json!({"resource_tags":{"Name":format!("retirement-fork-{}", uuid::Uuid::new_v4())}})).await;
        assert_eq!(workspace.status_code(), StatusCode::CREATED);
        let workspace_id = crate::requests::fixtures::uuid(&workspace.json::<Value>()["workspace_id"]);
        let fork_key = crate::requests::fixtures::issue_access_key(&ctx, workspace_id, target.owner_id).await;
        let fork = request.post("/api/schema-forks").add_header("Authorization", format!("Bearer {fork_key}"))
            .add_header("x-workspace-id", workspace_id.to_string())
            .json(&json!({"source_workspace_id":target.workspace_id,"source_schema_id":schemas[0],"source_schema_version":1})).await;
        assert_eq!(fork.status_code(), StatusCode::CREATED, "{}", fork.text());
        let fork_id = crate::requests::fixtures::uuid(&fork.json::<Value>()["fork_id"]);
        let entity = request.post("/api/entities")
            .add_header("Authorization", format!("Bearer {}", target.api_key))
            .add_header("x-workspace-id", target.workspace_id.to_string())
            .json(&json!({"entity_type":"task", "data":{"title":"retire me"}})).await;
        assert_eq!(entity.status_code(), StatusCode::CREATED, "{}", entity.text());
        let entity_id = crate::requests::fixtures::uuid(&entity.json::<Value>()["entity_id"]);
        retirement::disable_by_operator(&ctx.db, target.tenant_id, target.tenant_id).await.unwrap();
        retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id).await.unwrap();
        assert!(template_templates::Entity::find_by_id(template_id).one(&ctx.db).await.unwrap().is_none());
        assert!(schema_schemas::Entity::find_by_id(schemas[0]).one(&ctx.db).await.unwrap().is_none());
        assert!(entity_entities::Entity::find_by_id(entity_id).one(&ctx.db).await.unwrap().is_none());
        assert!(workspace_schema_forks::Entity::find_by_id(fork_id).one(&ctx.db).await.unwrap().is_none());
        assert!(workspace_schema_fork_heads::Entity::find().filter(workspace_schema_fork_heads::Column::ForkId.eq(fork_id)).one(&ctx.db).await.unwrap().is_none());
        assert!(schema_schemas::Entity::find_by_id(schemas[1]).one(&ctx.db).await.unwrap().is_some());
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {}", other.api_key))
            .await.assert_status(StatusCode::OK);
    }).await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn deletion_audit_failure_preserves_disabled_tenant_and_allows_retry() {
    if !crate::require_postgres_backend() {
        return;
    }

    boot_request::<App, _, _>(|request, ctx| async move {
        let target = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        retirement::disable_by_operator(&ctx.db, target.tenant_id, target.tenant_id).await.unwrap();
        let before = retirement::inventory(&ctx.db, target.tenant_id).await.unwrap();
        // Direct write (c): fails the last write without interfering with the already-committed disable event.
        ctx.db.execute_unprepared("ALTER TABLE tenant_retirement_events ADD CONSTRAINT reject_deleted_event CHECK (action <> 'deleted')")
            .await.unwrap();
        let error = retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id).await.unwrap_err();
        assert!(error.to_string().contains("reject_deleted_event"), "{error}");
        assert!(tenant_tenants::Model::find_by_id(&ctx.db, target.tenant_id).await.unwrap().disabled_at.is_some());
        assert!(workspace_workspaces::Entity::find_by_id(target.workspace_id).one(&ctx.db).await.unwrap().is_some());
        let after = retirement::inventory(&ctx.db, target.tenant_id).await.unwrap();
        assert_eq!(serde_json::to_value(&after).unwrap(), serde_json::to_value(&before).unwrap());
        let events = tenant_retirement_events::Entity::find().filter(Column::TenantId.eq(target.tenant_id))
            .all(&ctx.db).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].action, "disabled");
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {}", target.api_key))
            .await.assert_status(StatusCode::UNAUTHORIZED);
        ctx.db.execute_unprepared("ALTER TABLE tenant_retirement_events DROP CONSTRAINT reject_deleted_event")
            .await.unwrap();
        retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id).await.unwrap();
        assert!(tenant_tenants::Entity::find_by_id(target.tenant_id).one(&ctx.db).await.unwrap().is_none());
        let events = tenant_retirement_events::Entity::find().filter(Column::TenantId.eq(target.tenant_id))
            .all(&ctx.db).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events.iter().filter(|event| event.action == "deleted").count(), 1);
    }).await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn irreversible_cleanup_requires_disablement_and_preserves_root_identities() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let target = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        assert!(
            retirement::delete_by_operator(&ctx.db, target.tenant_id, other.tenant_id)
                .await
                .is_err()
        );
        assert!(matches!(
            retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id).await,
            Err(yorishiro::YorishiroError::Conflict { .. })
        ));
        retirement::disable_by_operator(&ctx.db, target.tenant_id, target.tenant_id)
            .await
            .unwrap();
        retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id)
            .await
            .unwrap();
        retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id)
            .await
            .unwrap();
        assert!(
            tenant_tenants::Entity::find_by_id(target.tenant_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            workspace_workspaces::Entity::find_by_id(target.workspace_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            user_users::Entity::find_by_id(target.owner_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            tenant_memberships::Entity::find()
                .filter(MembershipColumn::TenantId.eq(other.tenant_id))
                .filter(MembershipColumn::UserId.eq(target.owner_id))
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        let events = tenant_retirement_events::Entity::find()
            .filter(Column::TenantId.eq(target.tenant_id))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.action == "deleted")
                .count(),
            1
        );
        request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await
            .assert_status(StatusCode::OK);
        let missing = uuid::Uuid::new_v4();
        assert!(
            retirement::delete_by_operator(&ctx.db, missing, missing)
                .await
                .is_err()
        );
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn tenant_deletion_retains_root_accounts_and_deletes_tenant_users() {
    if !crate::require_postgres_backend() {
        return;
    }

    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let target = TestTenant::create(
            &request,
            &ctx,
            TenantArgs::default(),
        )
        .await;
        let other = TestTenant::create(
            &request,
            &ctx,
            TenantArgs::default(),
        )
        .await;
        let tenant_key = crate::requests::fixtures::issue_tenant_key(&ctx, target.tenant_id, target.owner_id).await;
        let created = request.post("/api/users")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"user_name":format!("retiring-user-{}", uuid::Uuid::new_v4()),"password":"tenant-user-password"})).await;
        created.assert_status(StatusCode::CREATED);
        let tenant_user_id: uuid::Uuid = crate::requests::fixtures::uuid(&created.json::<Value>()["user_id"]);

        retirement::disable_by_operator(&ctx.db, target.tenant_id, target.tenant_id)
            .await
            .unwrap();

        let guest = crate::requests::fixtures::create_member(
            &request,
            &ctx,
            other.tenant_id,
            "retiring-guest",
        )
        .await;
        assert!(
            user_users::delete_by_operator(&ctx.db, guest.id, guest.id)
                .await
                .is_err()
        );
        assert!(
            tenant_tenants::Entity::find_by_id(target.tenant_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );

        retirement::delete_by_operator(&ctx.db, target.tenant_id, target.tenant_id)
            .await
            .unwrap();
        assert!(
            tenant_tenants::Entity::find_by_id(target.tenant_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            user_users::Entity::find_by_id(tenant_user_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            user_users::Entity::find_by_id(target.owner_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            user_users::Entity::find_by_id(guest.id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            tenant_tenants::Entity::find_by_id(other.tenant_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
    })
    .await;
}

#[tokio::test]
#[cfg(feature = "enterprise")]
async fn retirement_audit_failure_rolls_back_disablement_and_allows_retry() {
    use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use yorishiro::models::_entities::tenant_retirement_events::Column as EventColumn;
    use yorishiro::models::{
        access_keys, query_embedding_requests as queries, queue_job_lifecycles as jobs,
        tenant_retirement_events, tenant_tenants,
    };

    if !crate::require_postgres_backend() {
        return;
    }

    boot_request::<App, _, _>(|request, ctx| async move {
        let target = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let (key, _) = yorishiro::models::tenancy::issue_login_key(
            &ctx.db, target.owner_id, None, Some(target.tenant_id),
        ).await.unwrap();
        let actor = access_keys::AuthContext {
            access_key_id: key.id, workspace_id: None, tenant_id: target.tenant_id,
            user_id: Some(target.owner_id),
        };
        let job_id = uuid::Uuid::now_v7();
        jobs::Entity::record_enqueue(&ctx.db, jobs::Enqueue {
            id: job_id, job_name: "retirement-rollback", worker_class: yorishiro::workers::embedding_sync::WorkerClass::Shared,
            workspace_id: Some(target.workspace_id), plan: None, concurrency_key: None, concurrency_limit: None,
        }).await.unwrap();
        let query_id = queries::Entity::open(&ctx.db, target.workspace_id, "retirement rollback", 60,
            chrono::Utc::now().fixed_offset() + chrono::Duration::minutes(1)).await.unwrap();
        let before = retirement::inventory(&ctx.db, target.tenant_id).await.unwrap();
        // Direct write (c): isolated DDL makes the final audit write fail after the earlier mutations execute.
        ctx.db.execute_unprepared("ALTER TABLE tenant_retirement_events ADD CONSTRAINT reject_retirement_audit CHECK (false)")
            .await.unwrap();
        let error = retirement::disable_as(&ctx.db, &actor, target.tenant_id).await.unwrap_err();
        assert!(error.to_string().contains("reject_retirement_audit"), "{error}");
        assert!(tenant_tenants::Model::find_by_id(&ctx.db, target.tenant_id).await.unwrap().disabled_at.is_none());
        assert_eq!(retirement::inventory(&ctx.db, target.tenant_id).await.unwrap().access_keys, before.access_keys);
        assert_eq!(jobs::Entity::find_by_id(job_id).one(&ctx.db).await.unwrap().unwrap().status, "queued");
        assert_eq!(queries::Entity::find_by_id(query_id).one(&ctx.db).await.unwrap().unwrap().status, "pending");
        assert_eq!(tenant_retirement_events::Entity::find().filter(EventColumn::TenantId.eq(target.tenant_id))
            .count(&ctx.db).await.unwrap(), 0);
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {}", key.plaintext))
            .await.assert_status(StatusCode::OK);
        ctx.db.execute_unprepared("ALTER TABLE tenant_retirement_events DROP CONSTRAINT reject_retirement_audit")
            .await.unwrap();
        retirement::disable_as(&ctx.db, &actor, target.tenant_id).await.unwrap();
        assert_eq!(jobs::Entity::find_by_id(job_id).one(&ctx.db).await.unwrap().unwrap().status, "cancelled");
        assert_eq!(queries::Entity::find_by_id(query_id).one(&ctx.db).await.unwrap().unwrap().status, "failed");
        assert_eq!(retirement::inventory(&ctx.db, target.tenant_id).await.unwrap().access_keys, 0);
        assert_eq!(tenant_retirement_events::Entity::find().filter(EventColumn::TenantId.eq(target.tenant_id))
            .count(&ctx.db).await.unwrap(), 1);
    }).await;
}

#[tokio::test]
#[cfg(feature = "enterprise")]
async fn disabled_tenant_rejects_credentials_issuance_and_discovery() {
    use yorishiro::models::tenancy;

    if !crate::require_postgres_backend() {
        return;
    }

    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let target = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let service = crate::requests::fixtures::create_key(&ctx.db, target.workspace_id, None)
            .await
            .unwrap();
        crate::requests::fixtures::disable_tenant(&ctx, target.tenant_id).await;
        for key in [&target.api_key, &service.plaintext] {
            request
                .get("/api/caller-identity")
                .add_header("Authorization", format!("Bearer {key}"))
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
        }
        for user_id in [None, Some(target.owner_id)] {
            assert!(matches!(
                crate::requests::fixtures::create_key(&ctx.db, target.workspace_id, user_id,).await,
                Err(yorishiro::YorishiroError::Unauthenticated)
            ));
        }
        assert!(
            tenancy::login_options(&ctx.db, target.owner_id)
                .await
                .unwrap()
                .is_empty()
        );
        request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await
            .assert_status(StatusCode::OK);
        assert!(
            retirement::inventory(&ctx.db, target.tenant_id)
                .await
                .is_ok()
        );
    })
    .await;
}

#[tokio::test]
#[cfg(feature = "enterprise")]
async fn retirement_inventory_does_not_expose_accounts() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let first = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let second = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        for tenant in [&first, &second] {
            let inventory = retirement::inventory(&ctx.db, tenant.tenant_id)
                .await
                .unwrap();
            assert_eq!(inventory.external_workspace_forks, 0);
            let body = serde_json::to_value(inventory).unwrap();
            assert!(!body.to_string().contains(&first.owner_id.to_string()));
            assert!(!body.to_string().contains(&first.api_key));
        }
    })
    .await;
}
