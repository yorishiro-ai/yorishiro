use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{self, TestTenant};

fn statement(effect: &str, principal: &str, actions: &[&str]) -> Value {
    json!({"Effect": effect, "Principal": principal, "Action": actions, "Resource": "*"})
}

fn document(statements: &[Value]) -> Value {
    json!({"Version": "2012-10-17", "Statement": statements})
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one resource policy is evaluated through its whole life"
)]
async fn a_resource_policy_grants_and_denies_beside_identity_policies() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let root = format!("Bearer {root_key}");
        let other = fixtures::rest_create_workspace(&request, &tenant.api_key).await;
        let member = fixtures::create_member(&request, &ctx, tenant.tenant_id, "guest").await;
        let member_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, member.id).await;
        let guest = format!("Bearer {member_key}");
        let name = format!("yrn:iam:{}:user/{}", tenant.tenant_id, member.user_name);
        let path = format!("/api/workspaces/{}", tenant.workspace_id);
        let policy_path = format!("{path}/policy");
        let status = async |url: &str, authorization: &str| {
            request
                .get(url)
                .add_header("Authorization", authorization)
                .await
                .status_code()
        };
        let put = async |document: Value| {
            request
                .put(&policy_path)
                .add_header("Authorization", &root)
                .json(&json!({"document": document}))
                .await
        };

        // Without a resource policy the member has nothing.
        assert_eq!(status(&policy_path, &root).await, StatusCode::NOT_FOUND);
        assert_eq!(status(&path, &guest).await, StatusCode::NOT_FOUND);
        assert_eq!(status("/api/entities", &guest).await, StatusCode::FORBIDDEN);

        let stored = put(document(&[statement(
            "Allow",
            &name,
            &[
                "workspace:GetWorkspace",
                "entity:ListEntities",
                "entity:SearchEntities",
            ],
        )]))
        .await;
        stored.assert_status_ok();
        let stored = stored.json::<Value>();
        assert_eq!(
            stored["document"]["Statement"][0]["Principal"],
            format!("yrn:iam:{}:user-id/{}", tenant.tenant_id, member.id)
        );
        let read = request
            .get(&policy_path)
            .add_header("Authorization", &root)
            .await;
        read.assert_status_ok();
        assert_eq!(read.json::<Value>(), stored);

        // The grant covers this workspace alone, so it is the one selected when none is named.
        assert_eq!(status(&path, &guest).await, StatusCode::OK);
        assert_eq!(
            status(&format!("/api/workspaces/{other}"), &guest).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(status("/api/entities", &guest).await, StatusCode::OK);
        let searched = request
            .post("/api/search/across")
            .add_header("Authorization", &guest)
            .json(&json!({"query_text": "anything"}))
            .await;
        searched.assert_status_ok();
        let searched = searched.json::<Value>();
        assert_eq!(
            searched["scopes"][0]["workspace_id"],
            json!(tenant.workspace_id)
        );
        assert_eq!(searched["scopes"].as_array().unwrap().len(), 1);
        // The member cannot manage the policy that grants them access.
        assert_eq!(status(&policy_path, &guest).await, StatusCode::FORBIDDEN);

        let simulated = request
            .post("/api/simulate-principal-policy")
            .add_header("Authorization", &root)
            .json(&json!({
                "user_id": member.id,
                "action": "workspace:GetWorkspace",
                "resource": fixtures::workspace_yrn(tenant.tenant_id, tenant.workspace_id),
            }))
            .await;
        simulated.assert_status_ok();
        let simulated = simulated.json::<Value>();
        assert_eq!(simulated["decision"], "allowed");
        assert_eq!(
            simulated["matched_policies"],
            json!(["workspace resource policy"])
        );

        // Listing workspaces is a tenant action, and what it shows follows the resource policy.
        let listing = fixtures::create_policy(
            &request,
            &root,
            "list-workspaces",
            &fixtures::policy_document("Allow", &["workspace:ListWorkspaces"], &["*".to_owned()]),
        )
        .await;
        request
            .put(&format!("/api/users/{}/policies/{listing}", member.id))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let listed = async |authorization: &str| {
            let response = request
                .get("/api/workspaces")
                .add_header("Authorization", authorization)
                .await;
            response.assert_status_ok();
            let mut ids: Vec<Uuid> = response
                .json::<Value>()
                .as_array()
                .unwrap()
                .iter()
                .map(|workspace| fixtures::uuid(&workspace["workspace_id"]))
                .collect();
            ids.sort();
            ids
        };
        let mut both = vec![tenant.workspace_id, other];
        both.sort();
        assert_eq!(listed(&guest).await, vec![tenant.workspace_id]);

        // An explicit Deny beats an identity Allow, but never reaches the root.
        fixtures::attach_managed_policy(
            &request,
            &ctx,
            tenant.tenant_id,
            member.id,
            "AdministratorAccess",
        )
        .await;
        assert_eq!(listed(&guest).await, both);
        put(document(&[statement(
            "Deny",
            "*",
            &["workspace:GetWorkspace"],
        )]))
        .await
        .assert_status_ok();
        assert_eq!(status(&path, &guest).await, StatusCode::NOT_FOUND);
        assert_eq!(listed(&guest).await, vec![other]);
        assert_eq!(status(&path, &root).await, StatusCode::OK);
        assert_eq!(listed(&root).await, both);

        request
            .delete(&policy_path)
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(status(&policy_path, &root).await, StatusCode::NOT_FOUND);
        assert_eq!(status(&path, &guest).await, StatusCode::OK);
    })
    .await;
}

#[tokio::test]
async fn a_resource_policy_names_only_this_workspace_and_this_tenant() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let root = format!("Bearer {root_key}");
        let other = fixtures::rest_create_workspace(&request, &tenant.api_key).await;
        let policy_path = format!("/api/workspaces/{}/policy", tenant.workspace_id);
        let allow = statement("Allow", "*", &["workspace:GetWorkspace"]);
        let with = |key: &str, value: Value| {
            let mut changed = allow.clone();
            changed[key] = value;
            changed
        };
        let mut without_principal = allow.clone();
        without_principal
            .as_object_mut()
            .unwrap()
            .remove("Principal");
        for refused in [
            without_principal,
            with(
                "Principal",
                json!(format!("yrn:iam:{}:user/guest", Uuid::new_v4())),
            ),
            with(
                "Principal",
                json!(format!("yrn:iam:{}:user/nobody", tenant.tenant_id)),
            ),
            with(
                "Principal",
                json!(format!(
                    "yrn:iam:{}:user-id/{}",
                    tenant.tenant_id,
                    Uuid::new_v4()
                )),
            ),
            with(
                "Resource",
                json!(fixtures::workspace_yrn(tenant.tenant_id, other)),
            ),
            with("Action", json!("iam:ListUsers")),
            with("Condition", json!({})),
        ] {
            request
                .put(&policy_path)
                .add_header("Authorization", &root)
                .json(&json!({"document": document(std::slice::from_ref(&refused))}))
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
        request
            .post("/api/policies")
            .add_header("Authorization", &root)
            .json(&json!({"name": "with-principal", "document": document(&[allow])}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

#[tokio::test]
async fn a_new_user_does_not_inherit_a_deleted_users_grant() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let root = format!("Bearer {root_key}");
        let path = format!("/api/workspaces/{}", tenant.workspace_id);
        let create = async || {
            let created = request
                .post("/api/users")
                .add_header("Authorization", &root)
                .json(&json!({"user_name": "guest", "password": "tenant-user-password"}))
                .await;
            created.assert_status(StatusCode::CREATED);
            fixtures::uuid(&created.json::<Value>()["user_id"])
        };
        let first = create().await;
        request
            .put(&format!("{path}/policy"))
            .add_header("Authorization", &root)
            .json(&json!({"document": document(&[statement(
                "Allow",
                &format!("yrn:iam:{}:user/guest", tenant.tenant_id),
                &["workspace:GetWorkspace"],
            )])}))
            .await
            .assert_status_ok();
        request
            .delete(&format!("/api/users/{first}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let second = create().await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, second).await;
        request
            .get(&path)
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}
