use crate::requests::boot_request;
use crate::requests::boot_request_with;
use axum::http::StatusCode;
use yorishiro::App;

#[tokio::test]
async fn long_term_credentials_exchange_for_temporary_bearer_tokens() {
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user = create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = issue_tenant_key(&ctx, tenant.tenant_id, user).await;
        let result = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"client"}}))
            .await;
        result.assert_status(StatusCode::CREATED);
        let key = result.json::<Value>();
        let basic = basic_authorization(&key);
        let form = json!({"grant_type":"client_credentials"});
        let token = request
            .post("/auth/token")
            .add_header("Authorization", &basic)
            .form(&form)
            .await;
        token.assert_status_ok();
        assert_eq!(token.headers()["cache-control"], "no-store");
        let token = token.json::<Value>();
        // The key inherits its issuer's login session, so the token never outlives it: just under twelve hours.
        let expires_in = token["expires_in"].as_u64().unwrap();
        assert!((43_000..=43_200).contains(&expires_in), "{expires_in}");
        assert_eq!(token["token_type"], "Bearer");
        let access_token = token["access_token"].as_str().unwrap();
        assert!(access_token.starts_with("YSIA"));
        let bearer = format!("Bearer {access_token}");
        request
            .get("/api/caller-identity")
            .add_header("Authorization", &bearer)
            .await
            .assert_status_ok();
        let denied = request
            .post("/auth/token")
            .add_header("Authorization", &bearer)
            .form(&form)
            .await;
        denied.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(denied.json::<Value>()["error"], "invalid_client");
        let pair = &key["credentials"];
        let form = json!({"grant_type":"client_credentials", "duration_seconds":900,
            "client_id":pair["YORISHIRO_ACCESS_KEY_ID"],
            "client_secret":pair["YORISHIRO_SECRET_ACCESS_KEY"]});
        let token = request.post("/auth/token").form(&form).await;
        token.assert_status_ok();
        assert_eq!(token.json::<Value>()["expires_in"], 900);
        let duplicate = request
            .post("/auth/token")
            .add_header("Authorization", &basic)
            .form(&form)
            .await;
        duplicate.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(duplicate.json::<Value>()["error"], "invalid_request");
    })
    .await;
}
#[tokio::test]
async fn signup_without_invite_creates_its_own_tenant() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        request
            .post("/auth/signup")
            .json(&serde_json::json!({"email":"weak@example.com", "password":"short"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let signup_response = request
            .post("/auth/signup")
            .json(&serde_json::json!({
                "email": "no-invite@example.com",
                "password": "correct-horse-battery-staple",
                "resource_tags": {"Name": "No Invite"},
            }))
            .await;
        assert_eq!(
            signup_response.status_code(),
            201,
            "response: {:?}",
            signup_response.text()
        );
        let signup_body: serde_json::Value = signup_response.json();
        assert_eq!(signup_body["email"], "no-invite@example.com");
        assert!(signup_body.get("role").is_none(), "signup response carries no role label");

        let login_response = request
            .post("/auth/root/login")
            .json(&serde_json::json!({
                "email": "no-invite@example.com",
                "password": "correct-horse-battery-staple",
            }))
            .await;
        assert_eq!(login_response.status_code(), StatusCode::OK);
        let login = login_response.json::<serde_json::Value>();
        assert_eq!(login["tenant_id"], signup_body["tenant_id"]);
        assert!(login.get("workspace_id").is_none());
        let workspaces = request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {}", login["access_key"].as_str().unwrap()))
            .await;
        workspaces.assert_status_ok();
        assert_eq!(workspaces.json::<serde_json::Value>(), serde_json::json!([]));
        request.post("/auth/login")
            .json(&serde_json::json!({"email":"no-invite@example.com", "password":"correct-horse-battery-staple"}))
            .await.assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}
/// `YORISHIRO_MAX_TENANTS` bounds invite-less signup the same way it bounds `/setup`: once the cap is reached, further signups are refused rather than growing the tenant count unbounded.
#[tokio::test]
async fn signup_without_invite_respects_the_tenant_cap() {
    let overrides = [crate::requests::max_tenants(1)];
    boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        let first = request
            .post("/auth/signup")
            .json(&serde_json::json!({
                "email": "first@example.com",
                "password": "correct-horse-battery-staple",
            }))
            .await;
        assert_eq!(
            first.status_code(),
            StatusCode::CREATED,
            "response: {:?}",
            first.text()
        );

        let second = request
            .post("/auth/signup")
            .json(&serde_json::json!({
                "email": "second@example.com",
                "password": "correct-horse-battery-staple",
            }))
            .await;
        assert_eq!(
            second.status_code(),
            StatusCode::CONFLICT,
            "response: {:?}",
            second.text()
        );
    })
    .await;
}

#[tokio::test]
async fn signup_cannot_raise_the_community_tenant_cap_with_configuration() {
    if !crate::require_postgres_backend() {
        return;
    }
    let overrides = [
        crate::requests::unlicensed(),
        crate::requests::max_tenants(100),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        for email in ["first@example.com", "second@example.com"] {
            let response = request
                .post("/auth/signup")
                .json(&serde_json::json!({
                    "email": email,
                    "password": "correct-horse-battery-staple",
                }))
                .await;
            if email.starts_with("first") {
                assert_eq!(response.status_code(), StatusCode::CREATED);
            } else {
                assert_eq!(response.status_code(), StatusCode::CONFLICT);
            }
        }
    })
    .await;
}

/// `db::lock_for_update` is what serializes `create_tenant`'s cap check; this fails without it.
#[tokio::test]
async fn login_issues_tenant_key_after_credentials_are_verified() {
    use sea_orm::TransactionTrait;
    boot_request::<App, _, _>(|request, ctx| async move {
        let args = crate::requests::fixtures::TenantArgs::default();
        let email = args.owner_email.clone();
        let password = args.owner_password.clone();
        let tenant = crate::requests::fixtures::TestTenant::create(&request, &ctx, args).await;
        let transaction = ctx.db.begin().await.unwrap();
        let other = yorishiro::models::tenancy::create_workspace(
            &transaction,
            tenant.tenant_id,
            &format!("login-selection-{}", uuid::Uuid::new_v4()),
            None,
        )
        .await
        .unwrap();
        transaction.commit().await.unwrap();
        let response = request
            .post("/auth/root/login")
            .json(&serde_json::json!({"email":email,"password":"wrong-password"}))
            .await;
        assert_eq!(response.status_code(), 401);
        let denied = response.json::<serde_json::Value>();
        assert!(denied["error"]["workspaces"].is_null());
        assert!(denied["error"]["memberships"].is_null());
        let response = request
            .post("/auth/root/login")
            .json(&serde_json::json!({"email":email,"password":password}))
            .await;
        assert_eq!(response.status_code(), 200, "{}", response.text());
        let body = response.json::<serde_json::Value>();
        assert_eq!(body["expires_in"], 3600);
        assert!(body["access_key"].as_str().unwrap().starts_with("YSIA"));
        assert_eq!(body["tenant_id"], tenant.tenant_id.to_string());
        assert!(body.get("workspace_id").is_none());
        assert_ne!(other.id, tenant.workspace_id);
    })
    .await;
}

#[tokio::test]
async fn login_without_membership_is_rejected() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let user = yorishiro::models::user_users::create_user(
            &ctx.db,
            &crate::requests::fixtures::unique_email("no-membership"),
            "hunter2-hunter2",
            serde_json::json!({}),
        )
        .await
        .unwrap();
        let response = request
            .post("/auth/root/login")
            .json(&serde_json::json!({"email":user.email,"password":"hunter2-hunter2"}))
            .await;
        assert_eq!(response.status_code(), 403);
    })
    .await;
}
