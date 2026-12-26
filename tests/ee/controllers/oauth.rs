//! Covers what is reachable without a live identity provider: the `status` shape, the unconfigured `404`s, an unreachable issuer failing loudly, `callback`'s rejection paths, and `find_or_create`'s provisioning rules called directly against `ctx.db` (matching how `tests/ee/controllers/stripe.rs` calls `tenant_billing::` functions).

use crate::requests::boot_request;
use crate::requests::boot_request_with;
use axum::http::StatusCode;
use axum::http::header;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use yorishiro::App;
use yorishiro::edition::ee::models::user_users::find_or_create;
use yorishiro::models::_entities::user_users;
use yorishiro::models::_entities::workspace_workspaces;

/// A loopback address nothing listens on, so `authorize`'s discovery fetch fails fast with a connection refusal rather than depending on real DNS/network reachability in CI.
const ISSUER_URL: &str = "http://127.0.0.1:1";
const CLIENT_ID: &str = "test-client";
const CLIENT_SECRET: &str = "test-client-secret";
const ISSUER_PATH: &str = "initializers.oauth.issuer_url";
const CLIENT_ID_PATH: &str = "initializers.oauth.client_id";
const CLIENT_SECRET_PATH: &str = "initializers.oauth.client_secret";

/// The OAuth provider the apps boot with.
fn oauth_overrides() -> [crate::requests::Override; 3] {
    [
        (ISSUER_PATH, ISSUER_URL.into()),
        (CLIENT_ID_PATH, CLIENT_ID.into()),
        (CLIENT_SECRET_PATH, CLIENT_SECRET.into()),
    ]
}

/// `GET /auth/oauth/status` answers 200 in both states this test sets, unconfigured and fully configured, reporting the difference in `enabled` rather than in the status code: a client deciding whether to show the "Sign in with SSO" button has no other way to tell "not configured" apart from "not present".
#[tokio::test]
async fn status_reports_disabled_when_unconfigured_and_enabled_when_configured() {
    let overrides = [
        (ISSUER_PATH, "".into()),
        (CLIENT_ID_PATH, "".into()),
        (CLIENT_SECRET_PATH, "".into()),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let disabled = request.get("/auth/oauth/status").await;
        assert_eq!(disabled.status_code(), StatusCode::OK);
        assert_eq!(
            disabled.json::<serde_json::Value>(),
            serde_json::json!({ "enabled": false })
        );

        let unchanged = request.get("/auth/oauth/status").await;
        assert_eq!(
            unchanged.json::<serde_json::Value>(),
            serde_json::json!({"enabled": false})
        );
        boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
            crate::requests::require_licence(&ctx);
            let enabled = request.get("/auth/oauth/status").await;
            assert_eq!(enabled.status_code(), StatusCode::OK);
            assert_eq!(
                enabled.json::<serde_json::Value>(),
                serde_json::json!({ "enabled": true })
            );
        })
        .await;
    })
    .await;
}

/// Partial resolved OAuth configuration must report 500 rather than panic or silently disable login.
#[tokio::test]
async fn status_errors_loudly_when_partially_configured() {
    let overrides = [
        (ISSUER_PATH, "https://idp.example.com".into()),
        (CLIENT_ID_PATH, "".into()),
        (CLIENT_SECRET_PATH, "".into()),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let response = request.get("/auth/oauth/status").await;

        assert_eq!(
            response.status_code(),
            500,
            "a set issuer with no client_id/client_secret must error, not panic or read as \
             disabled: {:?}",
            response.text()
        );
    })
    .await;
}

/// With no `YORISHIRO_OAUTH_ISSUER_URL` set, `authorize` and `callback` must answer exactly the same `404` a route that does not exist would: a prober must not be able to tell "unconfigured" apart from "absent".
#[tokio::test]
async fn authorize_and_callback_404_when_unconfigured() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let authorize = request.get("/auth/oauth/authorize").await;
        assert_eq!(
            authorize.status_code(),
            404,
            "response: {:?}",
            authorize.text()
        );

        let callback = request.get("/auth/oauth/callback?code=abc&state=xyz").await;
        assert_eq!(
            callback.status_code(),
            404,
            "response: {:?}",
            callback.text()
        );
    })
    .await;
}

/// Maintenance must refuse the callback before it provisions anyone or issues a login key, even though the identity provider delivers it as a `GET`.
#[tokio::test]
async fn read_only_maintenance_refuses_the_callback_before_it_writes() {
    boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        yorishiro::models::system_maintenance::set(
            &ctx.db,
            yorishiro::models::system_maintenance::MaintenanceMode::ReadOnly,
            30,
            None,
        )
        .await
        .expect("maintenance state is writable in the test database");
        let users_before = user_users::Entity::find().count(&ctx.db).await.unwrap();

        let callback = request
            .get("/auth/oauth/callback?code=abc&state=xyz")
            .add_header("x-request-id", "refused-callback")
            .await;

        assert_eq!(
            callback.status_code(),
            423,
            "the callback writes, so read-only maintenance must refuse it before it parses state: {:?}",
            callback.text()
        );
        assert_eq!(callback.header(header::RETRY_AFTER), "30");
        assert_eq!(
            user_users::Entity::find().count(&ctx.db).await.unwrap(),
            users_before,
            "a refused callback must not provision anyone"
        );
        let trail = yorishiro::models::api_events::Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::RequestId.eq("refused-callback"))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_ne!(trail, Vec::new(), "the refused callback is recorded");
        assert!(
            trail.iter().all(|row| !row.read_only),
            "the audit trail records the callback as a write: {trail:?}"
        );
    })
    .await;
}

/// `authorize` reaches the identity provider to fetch its discovery document before it can redirect anywhere, so a configured but unreachable issuer fails loudly with an internal error rather than a redirect to nowhere.
#[tokio::test]
async fn authorize_fails_loudly_against_an_unreachable_issuer() {
    boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let response = request.get("/auth/oauth/authorize").await;
        assert_eq!(
            response.status_code(),
            500,
            "an unreachable issuer must fail loudly, never redirect: {:?}",
            response.text()
        );
    })
    .await;
}

/// The provider itself reporting an error (the user declined consent, an app misconfiguration, ...) redirects to the login page's failure state rather than surfacing raw JSON to a browser mid-redirect, and clears the CSRF cookie so it is never reusable across two attempts.
#[tokio::test]
async fn callback_redirects_to_login_failure_when_the_provider_reports_an_error() {
    boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let response = request
            .get("/auth/oauth/callback?error=access_denied&error_description=user+declined")
            .await;

        assert_eq!(
            response.status_code(),
            302,
            "response: {:?}",
            response.text()
        );
        assert_eq!(
            response.header(header::LOCATION),
            "/#/login?error=oauth_failed"
        );
        assert!(
            response
                .header(header::SET_COOKIE)
                .to_str()
                .unwrap()
                .contains("Max-Age=0"),
            "the CSRF cookie must be cleared on this path too"
        );
    })
    .await;
}

/// A callback missing `code` or `state` (hit directly, without ever having visited `authorize`) redirects to the same login-failure state rather than a raw validation error.
#[tokio::test]
async fn callback_redirects_to_login_failure_when_code_or_state_is_missing() {
    boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let missing_state = request.get("/auth/oauth/callback?code=abc").await;
        assert_eq!(missing_state.status_code(), StatusCode::FOUND);
        assert_eq!(
            missing_state.header(header::LOCATION),
            "/#/login?error=oauth_failed"
        );

        let missing_code = request.get("/auth/oauth/callback?state=xyz").await;
        assert_eq!(missing_code.status_code(), StatusCode::FOUND);
        assert_eq!(
            missing_code.header(header::LOCATION),
            "/#/login?error=oauth_failed"
        );
    })
    .await;
}

/// A forged `state` (never issued by this process, so its HMAC signature cannot verify) is rejected with `401` before any provider is contacted: `handle_callback` checks `state` first.
#[tokio::test]
async fn callback_rejects_a_state_with_a_bad_signature() {
    boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let response = request
            .get("/auth/oauth/callback?code=abc&state=1234567890.deadbeef.verifier.notasignature")
            .await;

        assert_eq!(
            response.status_code(),
            StatusCode::UNAUTHORIZED,
            "response: {:?}",
            response.text()
        );
    })
    .await;
}

/// A `state` value signed correctly (under the deployment's own client secret, so the HMAC check that `callback_rejects_a_state_with_a_bad_signature` covers passes) but too old (older than `STATE_TTL_SECS`) is rejected the same `401` way: `state_token::verify`'s expiry check runs before the CSRF cookie is ever consulted.
#[tokio::test]
async fn callback_rejects_an_expired_state() {
    boot_request_with::<App, _, _>(&oauth_overrides(), |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let issued_at = chrono::Utc::now().timestamp() - 700; // past STATE_TTL_SECS (600)
        let state = yorishiro::edition::ee::controllers::oauth::state_token::issue_at(
            CLIENT_SECRET.as_bytes(),
            issued_at,
        )
        .state;

        let response = request
            .get(&format!("/auth/oauth/callback?code=abc&state={state}"))
            .await;

        assert_eq!(
            response.status_code(),
            401,
            "response: {:?}",
            response.text()
        );
    })
    .await;
}

/// A new identity at the tenant cap is refused without leaving a user row behind.
#[tokio::test]
async fn find_or_create_refuses_a_new_tenant_past_the_cap() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;

        for max_tenants in [Some(1), None] {
            if max_tenants.is_none() && crate::require_postgres_backend() {
                continue;
            }
            let result = find_or_create(
                &ctx.db,
                "oidc",
                "a-brand-new-subject",
                Some("newcomer@example.com"),
                None,
                max_tenants,
            )
            .await;
            match result {
                Err(yorishiro::YorishiroError::Conflict { message }) => {
                    assert!(
                        message.contains("tenant limit"),
                        "wrong Conflict message: {message}"
                    );
                }
                _ => panic!(
                    "a new identity past the cap must be refused with Conflict naming the \
                 tenant limit"
                ),
            }
            assert!(
                user_users::Entity::find()
                    .filter(user_users::Column::Email.eq("newcomer@example.com"))
                    .one(&ctx.db)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn first_oauth_login_creates_a_tenant_root_without_a_workspace() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        let user_id = find_or_create(
            &ctx.db,
            "oidc",
            "a-first-login-subject",
            Some("firstlogin@example.com"),
            None,
            Some(1),
        )
        .await
        .expect("first login provisioning");

        let returning_user_id = find_or_create(
            &ctx.db,
            "oidc",
            "a-first-login-subject",
            None,
            None,
            Some(1),
        )
        .await
        .expect("returning login at the tenant cap");
        assert_eq!(returning_user_id, user_id);

        let (_, tenant_id) =
            yorishiro::models::tenancy::issue_login_key(&ctx.db, user_id, None, None)
                .await
                .expect("first login can issue a tenant key without a workspace");
        let root = yorishiro::models::iam_tenant_roots::Entity::find_by_id(tenant_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("OAuth tenant root");
        assert_eq!(root.user_id, user_id);
        assert_eq!(
            workspace_workspaces::Entity::find()
                .filter(workspace_workspaces::Column::TenantId.eq(tenant_id))
                .count(&ctx.db)
                .await
                .unwrap(),
            0
        );
    })
    .await;
}

/// The rate limit reaches the OAuth entry points by the paths the edition names when it mounts them, not by anything the limiter itself knows.
#[tokio::test]
async fn oauth_entry_points_are_rate_limited_and_status_is_not() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        for path in ["/auth/oauth/authorize", "/auth/oauth/callback"] {
            let mut last_status = 0;
            for _ in 0..15 {
                last_status = request.get(path).await.status_code().as_u16();
            }
            assert_eq!(
                last_status, 429,
                "{path} must share the per-IP credential budget"
            );
        }
        for _ in 0..15 {
            assert_ne!(
                request.get("/auth/oauth/status").await.status_code(),
                StatusCode::TOO_MANY_REQUESTS,
                "status carries no secret and must stay unguarded"
            );
        }
    })
    .await;
}

mod state_token;
