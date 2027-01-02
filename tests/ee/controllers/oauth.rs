//! A tenant's identity provider, and signing in through it as an IAM user of that tenant.

use axum::http::{HeaderMap, StatusCode, header};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::_entities::user_users;
use yorishiro::models::tenant_identity_providers;

use crate::ee::services::oauth::identity_provider;
use crate::requests::boot_request_with;
use crate::requests::fixtures::{TenantArgs, TestTenant};

const PATH: &str = "/api/tenants/current/identity-provider";

/// Enough for several sign-ins in one test.
fn roomy_rate_limit() -> crate::requests::Override {
    ("settings.rate_limit.auth_max_requests", 1000.into())
}

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures"
)]
async fn configure(request: &loco_rs::TestServer, key: &str, issuer_url: &str, claim: &str) {
    request
        .put(PATH)
        .add_header("Authorization", bearer(key))
        .json(&json!({
            "issuer_url": issuer_url,
            "client_id": "client-id",
            "client_secret": "client-secret",
            "username_claim": claim,
        }))
        .await
        .assert_status(StatusCode::NO_CONTENT);
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures"
)]
async fn create_user(request: &loco_rs::TestServer, key: &str, name: &str) -> Uuid {
    let response = request
        .post("/api/users")
        .add_header("Authorization", bearer(key))
        .json(&json!({"user_name": name, "password": "hunter2-hunter2"}))
        .await;
    response.assert_status(StatusCode::CREATED);
    crate::requests::fixtures::uuid(&response.json::<Value>()["user_id"])
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures"
)]
/// Follows `authorize` to the callback as the same browser.
async fn sign_in(request: &loco_rs::TestServer, tenant_id: Uuid) -> (StatusCode, HeaderMap) {
    sign_in_through(request, tenant_id, tenant_id).await
}

/// [`sign_in`], with the response delivered to `callback_tenant`'s redirect URI.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures"
)]
async fn sign_in_through(
    request: &loco_rs::TestServer,
    tenant_id: Uuid,
    callback_tenant: Uuid,
) -> (StatusCode, HeaderMap) {
    let authorize = request
        .get(&format!("/auth/oauth/authorize?tenant_id={tenant_id}"))
        .await;
    authorize.assert_status(StatusCode::SEE_OTHER);
    let location = authorize.header(header::LOCATION);
    let url = reqwest::Url::parse(location.to_str().unwrap()).unwrap();
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    let cookie = authorize.header(header::SET_COOKIE);
    let cookie = cookie.to_str().unwrap().split(';').next().unwrap();
    let callback = request
        .get(&format!(
            "/auth/oauth/callback/{callback_tenant}?code=abc&state={state}"
        ))
        .add_header(header::COOKIE, cookie.to_owned())
        .await;
    (callback.status_code(), callback.headers().clone())
}

#[tokio::test]
async fn the_configured_provider_signs_in_the_iam_user_its_claim_names() {
    let provider =
        identity_provider(json!({"email": "SSO@example.com", "login": "sso@example.com"})).await;
    let issuer = provider.url.clone();
    boot_request_with::<App, _, _>(&[roomy_rate_limit()], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::new(&request, &ctx).await;
        let user_id = create_user(&request, &tenant.api_key, "sso@example.com").await;

        for claim in ["email", "login"] {
            configure(&request, &tenant.api_key, &issuer, claim).await;
            let users = user_users::Entity::find().count(&ctx.db).await.unwrap();

            let (status, headers) = sign_in(&request, tenant.tenant_id).await;

            assert_eq!(status, StatusCode::FOUND);
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            let key = headers[header::LOCATION]
                .to_str()
                .unwrap()
                .strip_prefix("/#access_key=")
                .unwrap()
                .to_owned();
            let identity = request
                .get("/api/caller-identity")
                .add_header("Authorization", bearer(&key))
                .await;
            identity.assert_status_ok();
            assert!(
                identity.text().contains(&user_id.to_string()),
                "{}",
                identity.text()
            );
            assert_eq!(
                user_users::Entity::find().count(&ctx.db).await.unwrap(),
                users
            );
        }

        let read = request
            .get(PATH)
            .add_header("Authorization", bearer(&tenant.api_key))
            .await;
        read.assert_status_ok();
        assert_eq!(
            read.json::<Value>(),
            json!({"issuer_url": issuer, "client_id": "client-id", "username_claim": "login"})
        );
        let stored = tenant_identity_providers::Entity::find_by_id(tenant.tenant_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.client_secret.contains("client-secret"));

        request
            .delete(PATH)
            .add_header("Authorization", bearer(&tenant.api_key))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!(
                "/auth/oauth/authorize?tenant_id={}",
                tenant.tenant_id
            ))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn an_unknown_user_the_root_and_an_unverified_email_are_refused() {
    let root = TenantArgs::default();
    let cases = [
        json!({"email": "nobody@example.com"}),
        json!({"email": root.owner_email.clone()}),
        json!({"email_verified": false}),
        json!({"email_verified": null}),
    ];
    let mut providers = Vec::new();
    for changes in cases {
        providers.push(identity_provider(changes).await);
    }
    let issuers: Vec<String> = providers
        .iter()
        .map(|provider| provider.url.clone())
        .collect();
    boot_request_with::<App, _, _>(&[roomy_rate_limit()], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, root).await;
        create_user(&request, &tenant.api_key, "sso@example.com").await;

        for issuer in issuers {
            configure(&request, &tenant.api_key, &issuer, "email").await;
            let (status, _) = sign_in(&request, tenant.tenant_id).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
    })
    .await;
}

#[tokio::test]
async fn a_sign_in_reaches_only_the_tenant_it_started_with() {
    if !crate::require_postgres_backend() {
        return;
    }
    let provider = identity_provider(json!({})).await;
    let issuer = provider.url.clone();
    let overrides = [roomy_rate_limit(), crate::requests::max_tenants(0)];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let with_user = TestTenant::new(&request, &ctx).await;
        let other = TestTenant::new(&request, &ctx).await;
        create_user(&request, &with_user.api_key, "sso@example.com").await;

        request
            .get(&format!(
                "/auth/oauth/authorize?tenant_id={}",
                other.tenant_id
            ))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        configure(&request, &other.api_key, &issuer, "email").await;
        let (status, _) = sign_in(&request, other.tenant_id).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // A response delivered to another tenant's redirect URI is refused, even though that tenant has the named user too.
        create_user(&request, &other.api_key, "sso@example.com").await;
        configure(&request, &with_user.api_key, &issuer, "email").await;
        let (status, _) = sign_in_through(&request, with_user.tenant_id, other.tenant_id).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        request
            .delete(PATH)
            .add_header("Authorization", bearer(&with_user.api_key))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(PATH)
            .add_header("Authorization", bearer(&with_user.api_key))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn managing_the_provider_needs_the_iam_actions() {
    boot_request_with::<App, _, _>(&[roomy_rate_limit()], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::new(&request, &ctx).await;
        configure(
            &request,
            &tenant.api_key,
            "https://idp.example.com",
            "email",
        )
        .await;
        let reader_id =
            crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await;
        let reader =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, reader_id).await;
        let member =
            crate::requests::fixtures::issue_member_key(&request, &ctx, tenant.tenant_id).await;
        let body = json!({
            "issuer_url": "https://other.example.com",
            "client_id": "client-id",
            "client_secret": "client-secret",
        });

        request
            .get(PATH)
            .add_header("Authorization", bearer(&reader))
            .await
            .assert_status_ok();
        request
            .get(PATH)
            .add_header("Authorization", bearer(&member))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        for key in [&reader, &member] {
            request
                .put(PATH)
                .add_header("Authorization", bearer(key))
                .json(&body)
                .await
                .assert_status(StatusCode::FORBIDDEN);
            request
                .delete(PATH)
                .add_header("Authorization", bearer(key))
                .await
                .assert_status(StatusCode::FORBIDDEN);
        }
    })
    .await;
}

#[tokio::test]
async fn an_issuer_on_a_private_network_or_over_plain_http_is_refused() {
    boot_request_with::<App, _, _>(&[roomy_rate_limit()], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::new(&request, &ctx).await;
        for issuer_url in ["https://10.0.0.1", "http://idp.example"] {
            request
                .put(PATH)
                .add_header("Authorization", bearer(&tenant.api_key))
                .json(&json!({
                    "issuer_url": issuer_url,
                    "client_id": "client-id",
                    "client_secret": "client-secret",
                }))
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
    })
    .await;
}

#[tokio::test]
async fn retiring_a_tenant_removes_its_provider() {
    boot_request_with::<App, _, _>(&[roomy_rate_limit()], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::new(&request, &ctx).await;
        configure(
            &request,
            &tenant.api_key,
            "https://idp.example.com",
            "email",
        )
        .await;

        crate::requests::fixtures::disable_tenant(&ctx, tenant.tenant_id).await;
        yorishiro::models::tenant_tenants::retirement::delete_by_operator(
            &ctx.db,
            tenant.tenant_id,
            tenant.tenant_id,
        )
        .await
        .unwrap();

        assert_eq!(
            tenant_identity_providers::Entity::find()
                .count(&ctx.db)
                .await
                .unwrap(),
            0
        );
    })
    .await;
}

/// Maintenance must refuse the callback before it issues a login key, even though the identity provider delivers it as a `GET`.
#[tokio::test]
async fn read_only_maintenance_refuses_the_callback_before_it_writes() {
    boot_request_with::<App, _, _>(&[], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        yorishiro::models::system_maintenance::set(
            &ctx.db,
            yorishiro::models::system_maintenance::MaintenanceMode::ReadOnly,
            30,
            None,
        )
        .await
        .expect("maintenance state is writable in the test database");

        let callback = request
            .get("/auth/oauth/callback/00000000-0000-0000-0000-000000000000?code=abc&state=xyz")
            .add_header("x-request-id", "refused-callback")
            .await;

        assert_eq!(
            callback.status_code(),
            423,
            "the callback writes, so read-only maintenance must refuse it before it parses state: {:?}",
            callback.text()
        );
        assert_eq!(callback.header(header::RETRY_AFTER), "30");
        let trail = yorishiro::models::api_events::Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::RequestId.eq("refused-callback"))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(
            trail,
            Vec::new(),
            "an anonymous call with no tenant goes to the log only"
        );
    })
    .await;
}

/// `authorize` fetches the discovery document before it can redirect anywhere, so a provider that does not answer fails loudly, within the configured timeout.
#[tokio::test]
async fn authorize_fails_loudly_against_a_provider_that_does_not_answer() {
    let provider = crate::http_stub::HttpStub::stalled().await;
    let issuer = provider.url.clone();
    let overrides = [("settings.http_timeouts.oauth_discovery_seconds", 1.into())];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::new(&request, &ctx).await;
        configure(&request, &tenant.api_key, &issuer, "email").await;

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            request
                .get(&format!(
                    "/auth/oauth/authorize?tenant_id={}",
                    tenant.tenant_id
                ))
                .await
        })
        .await
        .expect("the configured timeout is used")
        .assert_status_internal_server_error();
    })
    .await;
}

/// The provider itself reporting an error (the user declined consent, an app misconfiguration, ...) redirects to the login page's failure state rather than surfacing raw JSON to a browser mid-redirect, and clears the CSRF cookie so it is never reusable across two attempts.
/// So does a callback missing `code` or `state`.
#[tokio::test]
async fn a_callback_without_an_authorization_redirects_to_the_login_failure() {
    boot_request_with::<App, _, _>(&[], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        for query in ["error=access_denied", "code=abc", "state=xyz"] {
            let response = request
                .get(&format!("/auth/oauth/callback/{}?{query}", Uuid::nil()))
                .await;
            response.assert_status(StatusCode::FOUND);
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
        }
    })
    .await;
}

/// A forged `state` is rejected before any provider is looked up or contacted.
#[tokio::test]
async fn callback_rejects_a_state_with_a_bad_signature() {
    boot_request_with::<App, _, _>(&[], |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        request
            .get(&format!(
                "/auth/oauth/callback/00000000-0000-0000-0000-000000000000?code=abc&state=1234567890.{}.deadbeef.verifier.notasignature",
                Uuid::nil()
            ))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

/// The rate limit reaches the OAuth entry points by the paths the edition names when it mounts them, not by anything the limiter itself knows.
#[tokio::test]
async fn oauth_entry_points_are_rate_limited() {
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        for path in [
            "/auth/oauth/authorize",
            "/auth/oauth/callback/00000000-0000-0000-0000-000000000000",
        ] {
            let mut last_status = 0;
            for _ in 0..15 {
                last_status = request.get(path).await.status_code().as_u16();
            }
            assert_eq!(
                last_status, 429,
                "{path} must share the per-IP credential budget"
            );
        }
    })
    .await;
}

mod state_token;
