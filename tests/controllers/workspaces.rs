use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};
use crate::requests::{boot_request, boot_request_with_timezone};
use axum::http::StatusCode;
use chrono::{Offset, TimeZone};
use uuid::Uuid;
use yorishiro::App;
#[cfg(feature = "enterprise")]
mod embedding_metadata;
mod mcp;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the same baseline is used across REST and MCP observations"
)]
async fn inbox_observation_tracks_state_changes_without_resetting_the_wait() {
    use crate::requests::fixtures;
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(
            &request,
            &auth,
            &json!({
                "name": "inbox",
                "entity_types": {"note": {"fields": {
                    "status": {"type": "string"},
                    "category": {"type": "string"},
                    "waiting_since": {"type": "string"},
                    "checked_at": {"type": "string"}
                }}}
            }),
        )
        .await;
        let waiting_since = "2026-01-01T00:00:00Z";
        let row = fixtures::create_entity(
            &request,
            &auth,
            &json!({
                "entity_type": "note",
                "data": {"category": "draft", "waiting_since": waiting_since}
            }),
        )
        .await;
        let id = row["entity_id"].as_str().unwrap();
        let scope = json!({
            "entity_type": "note",
            "category_field": "category",
            "status_field": "status",
            "waiting_since_field": "waiting_since",
            "last_checked_at_field": "checked_at",
            "dispositions": {"closed": "closed", "done": "decided"}
        });
        let path = format!("/api/workspaces/{}/inbox/observe", tenant.workspace_id);
        let before = request
            .post(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"scope": scope}))
            .await;
        before.assert_status_ok();
        let before = before.json::<Value>();
        assert_eq!(before["snapshot"]["exact"], true);
        assert_eq!(before["snapshot"]["stale_relations"], 0);
        assert_eq!(before["snapshot"]["retention"], json!({"demote": 0, "restore": 0}));
        assert_eq!(before["by_category"]["draft"]["undecided"], 1);
        assert_eq!(
            before["by_category"]["draft"]["oldest_waiting_since"],
            waiting_since
        );
        assert!(before["changes"].is_null());

        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"category": "review", "waiting_since": waiting_since, "checked_at": "2026-01-02T00:00:00Z"}}))
            .await
            .assert_status_ok();
        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let call = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "observe_workspace_inbox",
            json!({
                "workspace_id": tenant.workspace_id,
                "scope": scope,
                "previous": before["snapshot"],
                "limits": {"items": 1, "seconds": 60}
            }),
        )
        .await;
        let after = super::mcp::tool_result_json(&call);
        assert_eq!(after["changes"][0]["before"]["category"], "draft");
        assert_eq!(after["changes"][0]["after"]["category"], "review");
        assert_eq!(
            after["snapshot"]["items"][id]["waiting_since"],
            waiting_since
        );
        assert_eq!(
            after["snapshot"]["items"][id]["last_checked_at"],
            "2026-01-02T00:00:00Z"
        );
        assert_eq!(after["by_category"]["review"]["undecided"], 1);
        assert_eq!(after["count_changes"]["undecided"], 0);
        assert_eq!(after["escalated"], json!([{
            "item_id": id, "reasons": ["item_limit", "wait_limit"]
        }]));
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"category": "review", "status": "closed"}}))
            .await
            .assert_status_ok();
        let closed = request
            .post(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"scope": scope, "previous": after["snapshot"]}))
            .await;
        closed.assert_status_ok();
        let closed = closed.json::<Value>();
        assert_eq!(closed["count_changes"]["undecided"], -1);
        assert_eq!(closed["by_category"]["review"]["expected"], 1);
        assert_eq!(closed["by_category"]["review"]["closed"], 1);
    })
    .await;
}

#[tokio::test]
#[cfg(feature = "enterprise")]
async fn plan_workspace_quota_expires_without_erasing_manual_caps() {
    use std::sync::Arc;
    use yorishiro::edition::ee::controllers::middleware::edition::{LicenceClaims, LicenceState};
    let overrides = [("initializers.plan_policy_enabled", "true".into())];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let set_licence = |exp| {
            ctx.shared_store
                .insert(Arc::new(LicenceState::licensed(LicenceClaims {
                    sub: "quota-test".into(),
                    plan: "free".into(),
                    exp,
                })));
        };
        set_licence(chrono::Utc::now().timestamp() + 3600);
        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":format!("blocked-{}", Uuid::new_v4())}}))
            .await
            .assert_status(StatusCode::CONFLICT);
        set_licence(chrono::Utc::now().timestamp() - 1);
        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":format!("allowed-{}", Uuid::new_v4())}}))
            .await
            .assert_status(StatusCode::CREATED);
        crate::requests::fixtures::set_workspace_cap(&request, &tenant_key, 0).await;
        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":format!("manual-{}", Uuid::new_v4())}}))
            .await
            .assert_status(StatusCode::CONFLICT);
    })
    .await;
}

#[tokio::test]
#[cfg(feature = "enterprise")]
async fn disabled_plan_policy_ignores_free_quota_but_keeps_manual_cap() {
    let overrides = [("initializers.plan_policy_enabled", "false".into())];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        crate::requests::fixtures::install_licence(&ctx, "free");
        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":format!("off-{}", Uuid::new_v4())}}))
            .await
            .assert_status(StatusCode::CREATED);
        crate::requests::fixtures::set_workspace_cap(&request, &tenant_key, 0).await;
        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":format!("manual-off-{}", Uuid::new_v4())}}))
            .await
            .assert_status(StatusCode::CONFLICT);
    })
    .await;
}

#[tokio::test]
async fn workspace_fixed_names_ignore_case_and_survive_display_tag_changes() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = format!("Bearer {key}");
        let created = request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"TeamNotes","resource_tags":{"Name":"Shared notes"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let workspace: Value = created.json();
        assert_eq!(workspace["name"], "TeamNotes");
        let id = workspace["workspace_id"].as_str().unwrap();

        request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"teamnotes","resource_tags":{"Name":"Other notes"}}))
            .await
            .assert_status(StatusCode::CONFLICT);

        let path = format!("/api/workspaces/{id}");
        // A legacy `name` on update is a display name, so it never renames the workspace.
        let legacy = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"name":"Legacy","replace_max_entities":true}))
            .await;
        legacy.assert_status_ok();
        let legacy: Value = legacy.json();
        assert_eq!(legacy["name"], "TeamNotes");
        assert_eq!(legacy["resource_tags"]["Name"], "Legacy");
        let updated = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"resource_tags":{"Name":"Renamed"}}))
            .await;
        updated.assert_status_ok();
        let updated: Value = updated.json();
        assert_eq!(updated["name"], "TeamNotes");
        assert_eq!(updated["resource_tags"]["Name"], "Renamed");
    })
    .await;
}

#[tokio::test]
async fn owner_can_create_list_view_and_delete_workspaces() {
    boot_request_with_timezone::<App, _, _>("America/New_York", |request, ctx| async move {
        let timezone = ctx
            .config
            .settings::<yorishiro::data::settings::Settings>()
            .unwrap()
            .timezone;
        assert_ne!(
            timezone,
            chrono_tz::UTC,
            "test must boot with a non-default zone"
        );
        let args = TenantArgs::default();
        let initial_name = args.workspace_name.clone();
        let tenant = TestTenant::create(&request, &ctx, args).await;
        let tenant_id = tenant.tenant_id;
        let owner_id = tenant.owner_id;
        let tenant_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let owner_auth = format!("Bearer {tenant_key}");

        let response = request
            .post("/api/workspaces")
            .add_header("Authorization", &owner_auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"staging"}}))
            .await;
        assert_eq!(response.status_code(), StatusCode::CREATED);
        let body: serde_json::Value = response.json();
        assert_eq!(body["resource_tags"]["Name"], "staging");
        assert_eq!(body["tenant_id"], tenant_id.to_string());
        let created =
            chrono::DateTime::parse_from_rfc3339(body["created_at"].as_str().unwrap()).unwrap();
        assert_eq!(
            created.offset().fix(),
            created.with_timezone(&timezone).offset().fix()
        );
        let staging_id = body["workspace_id"].as_str().unwrap().to_string();

        let response = request
            .get("/api/workspaces")
            .add_header("Authorization", &owner_auth)
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        let names: Vec<&str> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["resource_tags"]["Name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&initial_name.as_str()));
        assert!(names.contains(&"staging"));
        for workspace in body.as_array().unwrap() {
            let created_at =
                chrono::DateTime::parse_from_rfc3339(workspace["created_at"].as_str().unwrap())
                    .unwrap();
            let expected_offset = timezone
                .offset_from_utc_datetime(&created_at.naive_utc())
                .fix()
                .local_minus_utc();
            assert_eq!(created_at.offset().local_minus_utc(), expected_offset);
        }

        let staging_key = issue_access_key(&ctx, staging_id.parse().unwrap(), owner_id).await;
        let response = request
            .get(&format!("/api/workspaces/{staging_id}"))
            .add_header("Authorization", format!("Bearer {staging_key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        assert_eq!(body["entity_count"], 0);
        assert_eq!(body["relation_count"], 0);
        assert_eq!(body["schema_count"], 0);
        let created_at =
            chrono::DateTime::parse_from_rfc3339(body["created_at"].as_str().unwrap()).unwrap();
        let expected_offset = timezone
            .offset_from_utc_datetime(&created_at.naive_utc())
            .fix()
            .local_minus_utc();
        assert_eq!(created_at.offset().local_minus_utc(), expected_offset);

        let response = request
            .delete(&format!("/api/workspaces/{staging_id}"))
            .add_header("Authorization", &owner_auth)
            .await;
        assert_eq!(response.status_code(), StatusCode::NO_CONTENT);

        let response = request
            .get(&format!("/api/workspaces/{staging_id}"))
            .add_header("Authorization", &owner_auth)
            .await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn mcp_workspace_mutations_use_the_configured_timezone() {
    use crate::controllers::mcp::{initialize, tool_result_json};

    boot_request_with_timezone::<App, _, _>("Asia/Tokyo", |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let session = initialize(&request, &tenant.api_key).await;
        let created = crate::controllers::mcp::call_tool(&request, &session, &key, "create_workspace", serde_json::json!({"name": "LocalTime", "resource_tags": {"Name": "local-time"}}))
        .await;
        let created = tool_result_json(&created);
        assert_eq!(created["name"], "LocalTime");
        let updated = crate::controllers::mcp::call_tool(&request, &session, &key, "update_workspace", serde_json::json!({"workspace_id": created["workspace_id"], "resource_tags": {"Name": "renamed"}}))
        .await;
        let updated = tool_result_json(&updated);
        assert_eq!(updated["resource_tags"]["Name"], "renamed");
        let timestamp = created["created_at"].as_str().unwrap();
        assert!(timestamp.ends_with("+09:00"), "{timestamp}");
        assert_eq!(updated["created_at"], created["created_at"]);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one paused authentication covers demotion and key revocation in sequence"
)]
async fn workspace_mutations_recheck_stale_administrator_contexts() {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter};
    use std::sync::Arc;
    use yorishiro::controllers::middleware::auth::Authenticator;
    use yorishiro::models::{access_keys, iam_user_policy_attachments, tenancy};

    struct PausedAuthentication {
        inner: Arc<dyn Authenticator>,
        resolved: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }

    #[loco_rs::prelude::async_trait]
    impl Authenticator for PausedAuthentication {
        async fn authenticate(
            &self,
            app: &loco_rs::app::AppContext,
            key: &access_keys::PresentedCredential<'_>,
            request: yorishiro::controllers::middleware::auth::PresentedRequest<'_>,
        ) -> Result<access_keys::AuthContext, yorishiro::YorishiroError> {
            let actor = self.inner.authenticate(app, key, request).await?;
            self.resolved.notify_one();
            self.resume.notified().await;
            Ok(actor)
        }
    }

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let admin = crate::requests::fixtures::create_member(
            &request,
            &ctx,
            tenant.tenant_id,
            "workspace-stale-admin",
        )
        .await;
        crate::requests::fixtures::attach_managed_policy(
            &request,
            &ctx,
            tenant.tenant_id,
            admin.id,
            "AdministratorAccess",
        )
        .await;
        let key =
            crate::requests::fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(admin.id))
                .await
                .unwrap();
        let actor = access_keys::AuthContext {
            access_key_id: key.id,
            workspace_id: None,
            tenant_id: tenant.tenant_id,
            user_id: Some(admin.id),
        };
        let resolved = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        ctx.shared_store.insert(Arc::new(PausedAuthentication {
            inner: ctx.shared_store.get::<Arc<dyn Authenticator>>().unwrap(),
            resolved: resolved.clone(),
            resume: resume.clone(),
        }) as Arc<dyn Authenticator>);
        let create = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .json(&serde_json::json!({"resource_tags":{"Name":"must-not-create"}}));
        let demote_after_authentication = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), resolved.notified())
                .await
                .expect("request must authenticate before demotion");
            // Direct write (c): the demotion lands while the request is paused after authentication, which a handler cannot be paused on.
            iam_user_policy_attachments::Entity::delete_many()
                .filter(iam_user_policy_attachments::Column::UserId.eq(admin.id))
                .exec(&ctx.db)
                .await
                .unwrap();
            resume.notify_one();
        };
        let (response, ()) = tokio::join!(async { create.await }, demote_after_authentication);
        response.assert_status(StatusCode::FORBIDDEN);
        assert!(matches!(
            tenancy::delete_workspace_as(&ctx.db, &actor, tenant.workspace_id).await,
            Err(yorishiro::YorishiroError::AccessDenied { .. })
        ));
        // Direct write (c): restores the administrator grant that the injected demotion removed.
        iam_user_policy_attachments::ActiveModel {
            tenant_id: sea_orm::ActiveValue::Set(tenant.tenant_id),
            user_id: sea_orm::ActiveValue::Set(admin.id),
            policy_id: sea_orm::ActiveValue::Set(
                yorishiro::models::iam::builtin::managed_policy_id("AdministratorAccess").unwrap(),
            ),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        let create = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {}", key.plaintext))
            .json(&serde_json::json!({"resource_tags":{"Name":"must-not-create"}}));
        let revoke_after_authentication = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), resolved.notified())
                .await
                .expect("request must authenticate before revocation");
            crate::requests::fixtures::revoke_key(&ctx, key.id).await;
            resume.notify_one();
        };
        let (response, ()) = tokio::join!(async { create.await }, revoke_after_authentication);
        response.assert_status(StatusCode::UNAUTHORIZED);
        assert!(matches!(
            tenancy::delete_workspace_as(&ctx.db, &actor, tenant.workspace_id).await,
            Err(yorishiro::YorishiroError::Unauthenticated)
        ));
    })
    .await;
}

#[tokio::test]
async fn cannot_delete_a_tenants_only_workspace() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let main_id = tenant.workspace_id;
        let owner_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;

        let response = request
            .delete(&format!("/api/workspaces/{main_id}"))
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::CONFLICT);
    })
    .await;
}

#[tokio::test]
async fn member_role_cannot_create_or_delete_workspaces() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant {
            tenant_id,
            workspace_id: main_id,
            ..
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let member_key =
            crate::requests::fixtures::issue_member_key(&request, &ctx, tenant_id).await;

        let response = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {member_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"staging"}}))
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);

        let response = request
            .delete(&format!("/api/workspaces/{main_id}"))
            .add_header("Authorization", format!("Bearer {member_key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);

        let response = request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {member_key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
#[cfg(feature = "enterprise")]
async fn workspace_endpoints_enforce_tenant_isolation() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let TestTenant {
            api_key: owner_a_key,
            ..
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let TestTenant {
            workspace_id: workspace_b,
            ..
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        // Tenant A's key must not reach tenant B's workspace by guessing its id: workspace_workspaces has no RLS, so each route has to check the tenant itself.
        let path = format!("/api/workspaces/{workspace_b}");
        let inbox = serde_json::json!({"scope": {"entity_type": "note", "status_field": "status", "dispositions": {}}});
        for response in [
            request.get(&path),
            request.patch(&path).json(&serde_json::json!({})),
            request.delete(&path),
            request.get(&format!("{path}/versioning")),
            request
                .put(&format!("{path}/versioning"))
                .json(&serde_json::json!({"versioning": "enabled"})),
            request.get(&format!("{path}/deletion-preview")),
            request.post(&format!("{path}/inbox/observe")).json(&inbox),
        ] {
            let response = response
                .add_header("Authorization", format!("Bearer {owner_a_key}"))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::NOT_FOUND,
                "{}",
                response.text()
            );
        }
    })
    .await;
}

/// A new workspace waits for its first schema, and the first schema creation activates it and records the version.
#[tokio::test]
async fn a_new_workspace_becomes_active_on_first_schema() {
    use serde_json::Value;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;

        let listed = request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .await;
        listed.assert_status(StatusCode::OK);
        let row = listed
            .json::<Vec<Value>>()
            .into_iter()
            .find(|workspace| workspace["workspace_id"] == serde_json::json!(tenant.workspace_id))
            .expect("the new workspace is listed");
        assert_eq!(row["status"], "schema_pending", "row: {row:?}");
        assert!(row["schema_id"].is_null(), "row: {row:?}");

        let definition = serde_json::json!({
            "name": "lifecycle",
            "entity_types": {
                "note": { "fields": { "title": { "type": "string" } } }
            }
        });
        let schema_id = crate::requests::fixtures::create_schema(
            &request,
            &format!("Bearer {}", tenant.api_key),
            &definition,
        )
        .await["schema"]["schema_id"]
            .as_str()
            .unwrap()
            .to_owned();

        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"rejected"}, "schema_id":null}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        let listed = request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .await;
        listed.assert_status(StatusCode::OK);
        let row = listed
            .json::<Vec<Value>>()
            .into_iter()
            .find(|workspace| workspace["workspace_id"] == serde_json::json!(tenant.workspace_id))
            .expect("the new workspace is listed");
        assert_eq!(row["status"], "active", "row: {row:?}");
        assert_eq!(row["schema_id"], schema_id, "row: {row:?}");
    })
    .await;
}

/// A workspace is identified by its id, so two workspaces may carry the same `Name` tag.
#[tokio::test]
async fn workspaces_may_share_a_display_name() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = format!("Bearer {key}");
        let create = || {
            request
                .post("/api/workspaces")
                .add_header("Authorization", auth.clone())
                .json(&serde_json::json!({"resource_tags":{"Name":"demo"}}))
        };
        let first = create().await;
        first.assert_status(StatusCode::CREATED);
        let second = create().await;
        second.assert_status(StatusCode::CREATED);
        for response in [first, second] {
            let workspace = response.json::<serde_json::Value>();
            let id: Uuid = crate::requests::fixtures::uuid(&workspace["workspace_id"]);
            assert_eq!(workspace["name"], format!("workspace-{}", id.simple()));
            assert_eq!(workspace["resource_tags"]["Name"], "demo");
        }
    })
    .await;
}

#[tokio::test]
async fn a_negative_entity_limit_is_rejected_when_creating_a_workspace() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"negative"},"max_entities":-1}))
            .await
            .assert_status(StatusCode::CONFLICT);
    })
    .await;
}

#[tokio::test]
async fn a_missing_workspace_is_not_found_for_selection_and_for_delete() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let missing = Uuid::new_v4();
        let selected = request
            .get("/api/schemas")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_header("x-workspace-id", missing.to_string())
            .await;
        selected.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(
            selected.json::<serde_json::Value>()["error"]["message"],
            "resource was not found"
        );
        let deleted = request
            .delete(&format!("/api/workspaces/{missing}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        deleted.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(
            deleted.json::<serde_json::Value>()["error"]["message"],
            "workspace not found"
        );
    })
    .await;
}

#[tokio::test]
async fn a_workspace_without_vectors_reports_the_deployment_embedding() {
    let overrides = [
        ("settings.embedding.provider", "openai".into()),
        ("settings.embedding.base_url", "http://127.0.0.1:9".into()),
        ("settings.embedding.model", "default-model".into()),
        ("settings.embedding.dimensions", 768.into()),
    ];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let listed = request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await;
        listed.assert_status(StatusCode::OK);
        let listed: serde_json::Value = listed.json();
        assert_eq!(listed[0]["embedding_model"], "default-model", "{listed}");
        assert_eq!(listed[0]["embedding_dimensions"], 768, "{listed}");
        let id = listed[0]["workspace_id"].as_str().unwrap();
        let detail = request
            .get(&format!("/api/workspaces/{id}"))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await
            .json::<serde_json::Value>();
        assert_eq!(detail["embedding_model"], "default-model", "{detail}");
        assert_eq!(detail["embedding_dimensions"], 768, "{detail}");
    })
    .await;
}

#[tokio::test]
async fn a_legacy_display_name_creates_a_generated_fixed_name() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = format!("Bearer {key}");
        let created = request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"営業 チーム"}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created: Value = created.json();
        assert!(created["name"].as_str().unwrap().starts_with("workspace-"));
        assert_eq!(created["resource_tags"]["Name"], "営業 チーム");
        request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"   "}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

#[tokio::test]
async fn deletion_preview_reports_counts_and_changes_nothing() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = format!("Bearer {key}");

        let only = request
            .get(&format!(
                "/api/workspaces/{}/deletion-preview",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(only.status_code(), StatusCode::OK);
        let only: serde_json::Value = only.json();
        assert_eq!(only["can_delete"], false, "{only}");
        assert!(only["blocked_reason"].is_string(), "{only}");

        let created = request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"staging"}}))
            .await;
        assert_eq!(created.status_code(), StatusCode::CREATED);
        let created: serde_json::Value = created.json();
        let staging_id = created["workspace_id"].as_str().unwrap();

        let preview = request
            .get(&format!("/api/workspaces/{staging_id}/deletion-preview"))
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(preview.status_code(), StatusCode::OK);
        let preview: serde_json::Value = preview.json();
        assert_eq!(preview["workspace_id"], staging_id);
        assert_eq!(preview["entity_count"], 0);
        assert_eq!(preview["reversible"], false);
        assert_eq!(preview["can_delete"], true);
        assert!(preview["blocked_reason"].is_null(), "{preview}");

        let still_there = request
            .get(&format!("/api/workspaces/{staging_id}"))
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(
            still_there.status_code(),
            StatusCode::OK,
            "a preview deletes nothing"
        );

        request
            .delete(&format!("/api/workspaces/{staging_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("/api/workspaces/{staging_id}/deletion-preview"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one workspace is prepared with a deleted entity and an archived schema, then previewed by an administrator and a reader"
)]
async fn deletion_preview_counts_retained_data_and_reports_permission_refusals() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = format!("Bearer {key}");
        let created = request
            .post("/api/workspaces")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"staging"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let staging = created.json::<serde_json::Value>()["workspace_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .put(&format!("/api/workspaces/{staging}/versioning"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        // The second version archives the first, so the workspace holds one archived and one active schema.
        for _ in 0..2 {
            request
                .post("/api/schemas")
                .add_header("Authorization", &auth)
                .add_header("x-workspace-id", &staging)
                .json(&serde_json::json!({
                    "name": "note",
                    "entity_types": { "note": { "fields": { "title": { "type": "string", "required": true } } } }
                }))
                .await
                .assert_status(StatusCode::CREATED);
        }
        let entity = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &staging)
            .json(&serde_json::json!({"entity_type": "note", "data": {"title": "kept"}}))
            .await;
        entity.assert_status(StatusCode::CREATED);
        let entity_id = entity.json::<serde_json::Value>()["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .delete(&format!("/api/entities/{entity_id}"))
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &staging)
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let preview = request
            .get(&format!("/api/workspaces/{staging}/deletion-preview"))
            .add_header("Authorization", &auth)
            .await;
        preview.assert_status_ok();
        let preview: serde_json::Value = preview.json();
        assert_eq!(
            preview["entity_count"], 1,
            "a deleted entity that versioning keeps is removed with the workspace: {preview}"
        );
        assert_eq!(
            preview["schema_count"], 2,
            "the archived version counts too: {preview}"
        );
        assert_eq!(preview["can_delete"], true, "{preview}");

        // A caller who may read the workspace but not delete it is told so.
        let policy = request
            .post("/api/policies")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({
                "name": "staging-reader",
                "document": {"Version": "2012-10-17", "Statement": {
                    "Effect": "Allow",
                    "Action": "workspace:GetWorkspace",
                    "Resource": format!("yrn:workspace:{}:{staging}", tenant.tenant_id)
                }}
            }))
            .await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let user = request
            .post("/api/users")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"user_name":"reader","password":"tenant-user-password"}))
            .await
            .json::<serde_json::Value>();
        let user_id = user["user_id"].as_str().unwrap();
        request
            .put(&format!("/api/users/{user_id}/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let reader_key = crate::requests::fixtures::issue_tenant_key(
            &ctx,
            tenant.tenant_id,
            user_id.parse().unwrap(),
        )
        .await;
        let refused = request
            .get(&format!("/api/workspaces/{staging}/deletion-preview"))
            .add_header("Authorization", format!("Bearer {reader_key}"))
            .await;
        refused.assert_status_ok();
        let refused: serde_json::Value = refused.json();
        assert_eq!(refused["can_delete"], false, "{refused}");
        assert!(
            refused["blocked_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("not allowed")),
            "{refused}"
        );
    })
    .await;
}

#[tokio::test]
async fn inbox_observation_counts_independent_upstreams() {
    use crate::requests::fixtures;
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        for upstream in [
            Some(("log", "a1", "after_use")),
            Some(("log", "a1", "after_use")),
            Some(("log", "b2", "after_use")),
            Some(("log@a1", "b2", "after_use")),
            Some(("log", "a1@b2", "after_use")),
            Some(("survey", "c3", "before_use")),
            None,
        ] {
            let mut provenance = json!({"origin_kind": "researched"});
            if let Some((name, fingerprint, stated)) = upstream {
                provenance["upstream"] =
                    json!({"name": name, "fingerprint": fingerprint, "stated": stated});
            }
            fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type": "note", "data": {"title": "material"}, "provenance": provenance}),
            )
            .await;
        }
        let response = request
            .post(&format!(
                "/api/workspaces/{}/inbox/observe",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"scope": {
                "entity_type": "note", "status_field": "status", "dispositions": {}
            }}))
            .await;
        response.assert_status_ok();
        assert_eq!(
            response.json::<Value>()["attention"]["upstreams"],
            json!({"log": {"a1": 2, "b2": 1, "a1@b2": 1}, "log@a1": {"b2": 1}})
        );

        // An upstream is stamped when the record is made: it cannot be blank, added or changed later.
        let material = |upstream: Value| {
            let mut provenance = json!({"origin_kind": "researched"});
            if !upstream.is_null() {
                provenance["upstream"] = upstream;
            }
            json!({"entity_type": "note", "data": {"title": "material"}, "provenance": provenance})
        };
        let stamp = |name: &str| json!({"name": name, "fingerprint": "a1", "stated": "after_use"});
        request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&material(stamp(" ")))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        for (first, later, status) in [
            (Value::Null, stamp("log"), StatusCode::UNPROCESSABLE_ENTITY),
            (stamp("log"), stamp("survey"), StatusCode::UNPROCESSABLE_ENTITY),
            (stamp("log"), stamp("log"), StatusCode::OK),
            (stamp("log"), Value::Null, StatusCode::OK),
        ] {
            let created = fixtures::create_entity(&request, &auth, &material(first)).await;
            request
                .put(&format!(
                    "/api/entities/{}",
                    created["entity_id"].as_str().unwrap()
                ))
                .add_header("Authorization", &auth)
                .json(&json!({
                    "data": {"title": "material"},
                    "provenance": material(later)["provenance"]
                }))
                .await
                .assert_status(status);
        }

        // A restored state is other material than the one the upstream was stamped on.
        let versioned = request
            .put(&format!("/api/workspaces/{}/versioning", tenant.workspace_id))
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await;
        versioned.assert_status_ok();
        let created = fixtures::create_entity(&request, &auth, &material(stamp("log"))).await;
        let path = format!("/api/entities/{}", created["entity_id"].as_str().unwrap());
        request
            .put(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "rewritten"}}))
            .await
            .assert_status_ok();
        let restored = request
            .post(&format!("{path}/versions/1/restore"))
            .add_header("Authorization", &auth)
            .await;
        restored.assert_status_ok();
        assert!(restored.json::<Value>()["provenance"]["upstream"].is_null());
    })
    .await;
}

/// An observation names what needs a look, and a claim without evidence or an identity key is not counted as settled.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one observation covers every attention list"
)]
async fn inbox_observation_names_what_needs_a_look() {
    use crate::requests::fixtures;
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let fields: serde_json::Map<String, Value> = [
            "status",
            "key",
            "due",
            "trigger",
            "observer",
            "arrived",
            "planned",
            "effective",
            "addressee",
            "stage",
            "evidence",
            "opened",
        ]
        .into_iter()
        .map(|name| (name.to_owned(), json!({"type": "string"})))
        .collect();
        fixtures::create_schema(
            &request,
            &auth,
            &json!({"name": "attention", "entity_types": {
                "note": {"fields": fields},
                "source": {"fields": {"title": {"type": "string"}}}
            }, "relation_types": {"rests_on": {"source": "note", "target": "source"}}}),
        )
        .await;
        let create = |body: Value| {
            let request = &request;
            let auth = &auth;
            async move {
                fixtures::create_entity(request, auth, &body).await["entity_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            }
        };
        let source = create(json!({"entity_type": "source", "data": {"title": "one"},
            "provenance": {"origin_kind": "decided", "checks": [{"by": "owner", "compared_with": "the request",
                "at": "2026-01-01T00:00:00Z", "scope": "title", "quote": "one"}]}}))
        .await;
        let open = create(json!({"entity_type": "note", "data": {
            "due": "2026-01-01", "trigger": "a reply", "arrived": "2026-01-02T00:00:00Z",
            "planned": "reply", "effective": "review"
        }}))
        .await;
        let unkeyed = create(json!({"entity_type": "note", "data": {
            "status": "done", "addressee": "self", "stage": "verified"
        }}))
        .await;
        let settled = create(json!({"entity_type": "note", "data": {
            "status": "done", "key": "k", "stage": "verified", "evidence": source
        }}))
        .await;
        request
            .post("/api/relations")
            .add_header("Authorization", &auth)
            .json(&json!({"source_id": open, "target_id": source, "relation_type": "rests_on"}))
            .await
            .assert_status(StatusCode::CREATED);
        request
            .put(&format!("/api/entities/{source}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "one, then two"}}))
            .await
            .assert_status_ok();

        let response = request
            .post(&format!(
                "/api/workspaces/{}/inbox/observe",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"scope": {
                "entity_type": "note", "status_field": "status",
                "dispositions": {"done": "decided"}, "required_fields": ["key"],
                "due_field": "due", "as_of": "2026-01-01",
                "trigger_field": "trigger", "observer_field": "observer",
                "trigger_arrived_field": "arrived", "opened_field": "opened",
                "planned_signal_field": "planned", "effective_signal_field": "effective",
                "addressee_field": "addressee",
                "stage_field": "stage", "evidence_field": "evidence"
            }}))
            .await;
        response.assert_status_ok();
        let report = response.json::<Value>();
        let attention = &report["attention"];
        assert_eq!(report["undecided_count"], 2, "{report}");
        assert_eq!(attention["due"], json!([open]));
        assert_eq!(attention["arrived_unopened"], json!([open]));
        assert_eq!(attention["unwatched"], json!([open]));
        assert_eq!(attention["signal_mismatches"], json!({"unknown": 1}));
        assert_eq!(attention["by_addressee"]["self"]["count"], 1);
        assert_eq!(attention["by_addressee"]["unaddressed"]["count"], 1);
        assert_eq!(attention["authority"], json!({"unverified": 3}));
        assert_eq!(attention["stages"], json!({"verified": 1}), "{settled}");
        assert_eq!(attention["broken_evidence"], json!([unkeyed]));
        assert_eq!(report["weakened"][0]["item_id"], open);
        assert_eq!(report["weakened"][0]["cause"], "source_changed");

        // A diagnosis needs both fields it compares; an unnamed one is not measured.
        let partial = request
            .post(&format!(
                "/api/workspaces/{}/inbox/observe",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"scope": {
                "entity_type": "note", "status_field": "status", "dispositions": {},
                "trigger_arrived_field": "arrived", "stage_field": "stage"
            }}))
            .await
            .json::<Value>();
        assert_eq!(
            partial["attention"]["arrived_unopened"],
            json!([]),
            "{partial}"
        );
        assert_eq!(partial["attention"]["broken_evidence"], json!([]));
        assert_eq!(
            partial["attention"]["stages"],
            json!({"verified_unchecked": 2})
        );

        for blank in [
            json!({"evidence_field": ""}),
            json!({"required_fields": [" "]}),
        ] {
            let mut scope =
                json!({"entity_type": "note", "status_field": "status", "dispositions": {}});
            scope
                .as_object_mut()
                .unwrap()
                .extend(blank.as_object().unwrap().clone());
            request
                .post(&format!(
                    "/api/workspaces/{}/inbox/observe",
                    tenant.workspace_id
                ))
                .add_header("Authorization", &auth)
                .json(&json!({"scope": scope}))
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }

        let recall = request
            .get(&format!("/api/entities/{open}/recall"))
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(recall["relations"][0]["stale"], true, "{recall}");
        // The shallow neighbor drops `title`, which still holds the quoted text.
        assert_eq!(recall["relations"][0]["neighbor"]["lapsed_quotes"], json!([]), "{recall}");
    })
    .await;
}
