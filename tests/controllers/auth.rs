use crate::requests::boot_request;
use crate::requests::boot_request_with;
use axum::http::StatusCode;
use yorishiro::App;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one exchange is followed through to the key list, the caller identity and a rejected re-exchange"
)]
async fn long_term_credentials_exchange_for_temporary_bearer_tokens() {
    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys;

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
        // The parts are the same session, split the way an AWS SDK takes credentials.
        let parts = [
            token["access_key_id"].as_str().unwrap(),
            token["secret_access_key"].as_str().unwrap(),
            token["session_token"].as_str().unwrap(),
        ];
        assert_eq!(parts.join("_"), access_token);
        let bearer = format!("Bearer {access_token}");
        // The key list says which long-term key a temporary key came from.
        let listed = request
            .get("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .await;
        listed.assert_status_ok();
        let listed = listed.json::<Value>();
        // Sessions are not IAM access keys, so the exchanged key is not listed.
        assert!(
            !listed["keys"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["credential_kind"] == "temporary")
        );
        let long_term = listed["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["access_key_id"] == key["access_key_id"])
            .unwrap();
        assert_eq!(long_term["credential_kind"], "long_term");
        assert!(long_term["session_issuer_key_id"].is_null());
        let identity = request
            .get("/api/caller-identity")
            .add_header("Authorization", &bearer)
            .await;
        identity.assert_status_ok();
        let mcp = initialize(&request).await;
        let caller = call_tool(
            &request,
            &mcp,
            access_token,
            "get_caller_identity",
            json!({}),
        )
        .await;
        assert_eq!(tool_result_json(&caller), identity.json::<Value>());
        let bounded = request
            .post("/api/access-keys")
            .add_header("Authorization", &bearer)
            .json(&json!({"resource_tags":{"Name":"outlives-exchange"}}))
            .await;
        bounded.assert_status(StatusCode::CREATED);
        // The new key cannot outlast the session that issued it.
        let expires: chrono::DateTime<chrono::Utc> = bounded.json::<Value>()["expires_at"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            expires
                <= chrono::Utc::now()
                    + chrono::Duration::seconds(i64::try_from(expires_in).unwrap() + 5)
        );
        let denied = request
            .post("/auth/token")
            .add_header("Authorization", &bearer)
            .form(&form)
            .await;
        denied.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(denied.json::<Value>()["error"], "invalid_client");
        let pair = &key["credentials"];
        let explicit_credentials = json!({"grant_type":"client_credentials", "duration_seconds":900,
            "client_id":pair["YORISHIRO_ACCESS_KEY_ID"],
            "client_secret":pair["YORISHIRO_SECRET_ACCESS_KEY"]});
        let token = request
            .post("/auth/token")
            .form(&explicit_credentials)
            .await;
        token.assert_status_ok();
        assert_eq!(token.json::<Value>()["expires_in"], 900);
        let duplicate = request
            .post("/auth/token")
            .add_header("Authorization", &basic)
            .form(&explicit_credentials)
            .await;
        duplicate.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(duplicate.json::<Value>()["error"], "invalid_request");

        // The IAM user's configured sign-in lifetime caps an exchange that asks for longer.
        let mut user_row: yorishiro::models::_entities::user_users::ActiveModel =
            yorishiro::models::_entities::user_users::Entity::find_by_id(user)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .into();
        user_row.session_seconds = Set(Some(3_600));
        user_row.update(&ctx.db).await.unwrap();
        let capped = request
            .post("/auth/token")
            .add_header("Authorization", &basic)
            .form(&json!({"grant_type":"client_credentials","duration_seconds":7_200}))
            .await;
        capped.assert_status_ok();
        assert_eq!(capped.json::<Value>()["expires_in"], 3_600);

        // The key API does not create root keys. Model an existing root key to exercise its exchange.
        let key_id = key["access_key_id"]
            .as_str()
            .unwrap()
            .parse::<uuid::Uuid>()
            .unwrap();
        let mut existing: access_keys::ActiveModel = access_keys::Entity::find_by_id(key_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .into();
        existing.user_id = Set(Some(tenant.owner_id));
        existing.update(&ctx.db).await.unwrap();
        let root_session = request
            .post("/auth/token")
            .add_header("Authorization", &basic)
            .form(&json!({"grant_type":"client_credentials","duration_seconds":7_200}))
            .await;
        root_session.assert_status_ok();
        assert_eq!(root_session.json::<Value>()["expires_in"], 3_600);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one key is disabled, deleted and its user removed in turn"
)]
async fn exchanged_tokens_follow_user_state_independently_of_the_issuing_key() {
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys::{Column, Entity};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user = create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = issue_tenant_key(&ctx, tenant.tenant_id, user).await;
        let key = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"client"}}))
            .await;
        key.assert_status(StatusCode::CREATED);
        let key = key.json::<Value>();
        let basic = basic_authorization(&key);
        let form = json!({"grant_type":"client_credentials"});
        let exchange = || {
            request
                .post("/auth/token")
                .add_header("Authorization", &basic)
                .form(&form)
        };
        let token = exchange().await;
        token.assert_status_ok();
        let token = token.json::<Value>();
        let bearer = format!("Bearer {}", token["access_token"].as_str().unwrap());
        let key_id: uuid::Uuid = key["access_key_id"].as_str().unwrap().parse().unwrap();
        let children = Entity::find()
            .filter(Column::SessionIssuerKeyId.eq(key_id))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].session_source.as_deref(), Some("access_key"));
        for auth in [&bearer, &basic] {
            request
                .post("/auth/logout")
                .add_header("Authorization", auth)
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
        }

        let root_key = issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let root = format!("Bearer {root_key}");
        let admin =
            yorishiro::models::iam::builtin::managed_policy_id("AdministratorAccess").unwrap();
        request
            .get("/api/groups")
            .add_header("Authorization", &bearer)
            .await
            .assert_status_ok();
        request
            .delete(&format!("/api/users/{user}/policies/{admin}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get("/api/groups")
            .add_header("Authorization", &bearer)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        request
            .get("/api/caller-identity")
            .add_header("Authorization", &bearer)
            .await
            .assert_status_ok();

        let key_path = format!("/api/access-keys/{key_id}");
        request
            .patch(&key_path)
            .add_header("Authorization", &root)
            .json(&json!({"enabled":false}))
            .await
            .assert_status_ok();
        // Disabling the long-term key ends the temporary keys it issued at once, not at their own expiry.
        let child_identity = || {
            request
                .get("/api/caller-identity")
                .add_header("Authorization", &bearer)
        };
        child_identity()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        exchange().await.assert_status(StatusCode::UNAUTHORIZED);
        request
            .delete(&key_path)
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        child_identity()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        exchange().await.assert_status(StatusCode::UNAUTHORIZED);

        request
            .delete(&format!("/api/users/{user}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        child_identity()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn logout_revokes_only_the_presented_password_session_without_iam_grants() {
    use crate::requests::fixtures::{TenantArgs, TestTenant, create_member, issue_tenant_key};
    use sea_orm::EntityTrait;
    use serde_json::{Value, json};
    use yorishiro::models::access_keys::Entity;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let member = create_member(&request, &ctx, tenant.tenant_id, "member").await;
        let login = || {
            request.post("/auth/tenant/login").json(&json!({
                "tenant_id":tenant.tenant_id,"user_name":member.user_name,"password":"hunter2-hunter2"
            }))
        };
        let first = login().await;
        let second = login().await;
        first.assert_status_ok();
        second.assert_status_ok();
        let first = first.json::<Value>();
        let second = second.json::<Value>();
        let session_id: uuid::Uuid = first["access_key_id"].as_str().unwrap().parse().unwrap();
        let row = Entity::find_by_id(session_id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(row.session_source.as_deref(), Some("password"));
        assert_eq!(row.session_issuer_key_id, None);
        let first = format!("Bearer {}", first["access_key"].as_str().unwrap());
        let second = format!("Bearer {}", second["access_key"].as_str().unwrap());
        let legacy = format!("Bearer {}", issue_tenant_key(&ctx, tenant.tenant_id, member.id).await);
        let logout = |auth: &str| request.post("/auth/logout").add_header("Authorization", auth);
        let identity = |auth: &str| request.get("/api/caller-identity").add_header("Authorization", auth);
        // A key that is not a recorded sign-in cannot sign out.
        logout(&legacy).await.assert_status(StatusCode::UNAUTHORIZED);
        identity(&legacy).await.assert_status_ok();
        identity(&first).await.assert_status_ok();
        logout(&first).await.assert_status(StatusCode::NO_CONTENT);
        identity(&first).await.assert_status(StatusCode::UNAUTHORIZED);
        logout(&first).await.assert_status(StatusCode::UNAUTHORIZED);
        identity(&second).await.assert_status_ok();
    }).await;
}
#[tokio::test]
async fn a_password_session_uses_the_configured_lifetime_and_can_be_shortened() {
    use crate::requests::fixtures::{TenantArgs, TestTenant, issue_tenant_key};
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root = format!(
            "Bearer {}",
            issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await
        );
        // The configured lifetime must be in range.
        request.post("/api/users").add_header("Authorization", &root).json(&json!({
            "user_name":"duration-user","password":"a-test-user-password","session_seconds":3_599
        })).await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let created = request
            .post("/api/users")
            .add_header("Authorization", &root)
            .json(&json!({
                "user_name":"duration-user","password":"a-test-user-password","session_seconds":7_200
            }))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created = created.json::<Value>();
        assert_eq!(created["session_seconds"], 7_200);
        let login = |requested: Option<u32>| {
            request.post("/auth/tenant/login").json(&json!({
                "tenant_id":tenant.tenant_id,"user_name":"duration-user",
                "password":"a-test-user-password","duration_seconds":requested
            }))
        };
        let signed_in = login(None).await;
        signed_in.assert_status_ok();
        assert_eq!(signed_in.json::<Value>()["expires_in"], 7_200);
        let capped = login(Some(43_200)).await;
        capped.assert_status_ok();
        assert_eq!(capped.json::<Value>()["expires_in"], 7_200);
        let shortened = login(Some(900)).await;
        shortened.assert_status_ok();
        assert_eq!(shortened.json::<Value>()["expires_in"], 900);
        login(Some(129_601))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let user_id = created["user_id"].as_str().unwrap();
        let patch_duration = |seconds| request.patch(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &root)
            .json(&json!({"session_seconds": seconds}));
        patch_duration(7_776_001).await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        patch_duration(3_600).await.assert_status_ok();
        let minimum = login(None).await;
        minimum.assert_status_ok();
        assert_eq!(minimum.json::<Value>()["expires_in"], 3_600);
        patch_duration(7_776_000).await.assert_status_ok();
        let web = request.post("/auth/web/tenant/login")
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({
                "tenant_id":tenant.tenant_id,"user_name":"duration-user","password":"a-test-user-password"
            }))
            .await;
        web.assert_status_ok();
        assert_eq!(web.json::<Value>()["expires_in"], 7_776_000);
        assert!(web.headers()["set-cookie"].to_str().unwrap().ends_with("Max-Age=7776000"));
    })
    .await;
}

#[tokio::test]
async fn web_sessions_require_same_origin_and_logout_revokes_only_the_presented_cookie() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, _ctx| async move {
        let root = json!({"email":"web-root@example.com","password":"web-root-password"});
        request.post("/auth/signup").json(&root).await.assert_status(StatusCode::CREATED);
        let root_login = || request.post("/auth/web/root/login").json(&root);
        root_login().await.assert_status(StatusCode::FORBIDDEN);
        root_login().add_header("Sec-Fetch-Site", "cross-site").await.assert_status(StatusCode::FORBIDDEN);
        // A present Origin must match Host, whatever Sec-Fetch-Site says.
        root_login().add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Origin", "https://evil.example").add_header("Host", "example.test")
            .await.assert_status(StatusCode::FORBIDDEN);
        root_login().add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Origin", "https://example.test").add_header("Host", "example.test")
            .await.assert_status_ok();
        let root_login = || root_login().add_header("Sec-Fetch-Site", "same-origin");
        let signed_in = root_login().await;
        signed_in.assert_status_ok();
        assert_eq!(signed_in.headers()["cache-control"], "no-store");
        let set_cookie = signed_in.headers()["set-cookie"].to_str().unwrap();
        assert!(set_cookie.starts_with("__Host-yorishiro-session=YSIA"));
        assert!(set_cookie.ends_with("; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=3600"));
        let root_cookie = set_cookie.split(';').next().unwrap().to_owned();
        let signed_in = signed_in.json::<Value>();
        assert_eq!(signed_in["expires_in"], 3_600);
        assert!(signed_in.get("access_key").is_none());

        let create = || request.post("/api/users").add_header("Cookie", &root_cookie).json(&json!({
            "user_name":"web-member","password":"web-member-password"
        }));
        create().add_header("Sec-Fetch-Site", "same-site").await.assert_status(StatusCode::FORBIDDEN);
        create().await.assert_status(StatusCode::FORBIDDEN);
        create().add_header("Sec-Fetch-Site", "same-origin").await.assert_status(StatusCode::CREATED);
        let tenant_login = || request.post("/auth/web/tenant/login").add_header("Sec-Fetch-Site", "same-origin").json(&json!({
            "tenant_id":signed_in["tenant_id"],"user_name":"web-member","password":"web-member-password"
        }));
        let first = tenant_login().await;
        let second = tenant_login().await;
        first.assert_status_ok();
        second.assert_status_ok();
        let first_cookie = first.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        let second_cookie = second.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        assert_ne!(first_cookie, second_cookie);
        assert_eq!(first.json::<Value>()["expires_in"], 43_200);
        let identity = |cookie: &str| request.get("/api/caller-identity")
            .add_header("Sec-Fetch-Site", "same-origin").add_header("Cookie", cookie);
        identity(&first_cookie).await.assert_status_ok();
        identity(&first_cookie).add_header("Authorization", "Bearer invalid")
            .await.assert_status(StatusCode::UNAUTHORIZED);
        let raw_cookie = first_cookie.split_once('=').unwrap().1;
        // The cookie carries the same session credential a header would.
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {raw_cookie}"))
            .await.assert_status_ok();
        let logout = || request.post("/auth/web/logout").add_header("Cookie", &first_cookie);
        logout().add_header("Sec-Fetch-Site", "cross-site").await.assert_status(StatusCode::FORBIDDEN);
        identity(&first_cookie).await.assert_status_ok();
        let logged_out = logout().add_header("Sec-Fetch-Site", "same-origin").await;
        logged_out.assert_status(StatusCode::NO_CONTENT);
        assert_eq!(logged_out.headers()["set-cookie"],
            "__Host-yorishiro-session=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0");
        identity(&first_cookie).await.assert_status(StatusCode::UNAUTHORIZED);
        identity(second_cookie).await.assert_status_ok();
        identity(&root_cookie).await.assert_status_ok();
    }).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario walks browser approval, exchange, expiry, sign-out and a legacy session"
)]
async fn interactive_clients_reauthenticate_in_the_browser_without_long_term_keys() {
    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
    use aws_lc_rs::digest::{SHA256, digest};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, QueryOrder,
    };
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys;

    // Exercise multiple sign-ins and deliberate failures without waiting for the rate window.
    let overrides = [("settings.rate_limit.auth_max_requests", json!(30))];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let root = json!({"email":"client-root@example.com","password":"client-root-password"});
        let signup = request.post("/auth/signup").json(&root).await;
        signup.assert_status(StatusCode::CREATED);
        let tenant_id = signup.json::<Value>()["tenant_id"].clone();
        let browser_root = request.post("/auth/web/root/login")
            .add_header("Sec-Fetch-Site", "same-origin").json(&root).await;
        browser_root.assert_status_ok();
        let cookie = |headers: &axum::http::HeaderMap| {
            headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned()
        };
        let root_cookie = cookie(browser_root.headers());
        let member = json!({"user_name":"client-member","password":"client-member-password"});
        let created = request.post("/api/users").add_header("Cookie", &root_cookie)
            .add_header("Sec-Fetch-Site", "same-origin").json(&member).await;
        created.assert_status(StatusCode::CREATED);
        let user_id = created.json::<Value>()["user_id"].clone();

        let page = request.get("/auth/cli/login").await;
        page.assert_status_ok();
        assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));
        request.get("/auth/cli/login.js").await.assert_status_ok();
        let login = || request.post("/auth/web/tenant/login")
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"tenant_id":tenant_id,"user_name":member["user_name"],"password":member["password"]}));
        let authorize = |session: &str, verifier: &str| {
            let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
            request.post("/auth/cli/approve").add_header("Cookie", session)
                .json(&json!({"challenge":challenge,"user_id":user_id}))
        };
        let exchange = |code: &str, verifier: &str| request.post("/auth/cli/token")
            .json(&json!({"code":code,"verifier":verifier}));
        let verifier = URL_SAFE_NO_PAD.encode([17; 32]);
        let different_verifier = URL_SAFE_NO_PAD.encode([31; 32]);

        let first_login = login().await;
        first_login.assert_status_ok();
        let first_cookie = cookie(first_login.headers());
        authorize(&first_cookie, &verifier).add_header("Sec-Fetch-Site", "cross-site")
            .await.assert_status(StatusCode::FORBIDDEN);
        authorize(&root_cookie, &verifier).add_header("Sec-Fetch-Site", "same-origin")
            .await.assert_status(StatusCode::UNAUTHORIZED);
        // The approval is bound to the user the page signed in as, not just the cookie.
        request.post("/auth/cli/approve").add_header("Cookie", &first_cookie)
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"challenge":URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes())),"user_id":uuid::Uuid::new_v4()}))
            .await.assert_status(StatusCode::UNAUTHORIZED);
        let approved = authorize(&first_cookie, &verifier).add_header("Sec-Fetch-Site", "same-origin").await;
        approved.assert_status_ok();
        assert_eq!(approved.headers()["cache-control"], "no-store");
        let approved = approved.json::<Value>();
        let code = approved["code"].as_str().unwrap();
        exchange(code, &different_verifier).await.assert_status(StatusCode::UNAUTHORIZED);
        let first = exchange(code, &verifier).await;
        first.assert_status_ok();
        assert_eq!(first.headers()["cache-control"], "no-store");
        let first = first.json::<Value>();
        assert_eq!(first["expires_in"], 900);
        exchange(code, &verifier).await.assert_status(StatusCode::UNAUTHORIZED);
        let first_key = first["access_token"].as_str().unwrap();
        let identity = |key: &str| request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {key}"));
        assert_eq!(identity(first_key).await.json::<Value>()["user_id"], user_id);
        let mcp = initialize(&request).await;
        let caller = call_tool(&request, &mcp, first_key, "get_caller_identity", json!({})).await;
        assert_eq!(tool_result_json(&caller)["user_id"], user_id);

        let first_id = uuid::Uuid::parse_str(first["session_id"].as_str().unwrap()).unwrap();
        let row = access_keys::Entity::find_by_id(first_id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(row.session_source.as_deref(), Some("browser"));
        assert!(row.session_issuer_key_id.is_some());
        let mut row: access_keys::ActiveModel = row.into();
        row.expires_at = Set(Some((chrono::Utc::now() - chrono::Duration::seconds(1)).fixed_offset()));
        row.update(&ctx.db).await.unwrap();
        identity(first_key).await.assert_status(StatusCode::UNAUTHORIZED);

        let second_login = login().await;
        second_login.assert_status_ok();
        let second_cookie = cookie(second_login.headers());
        let user = uuid::Uuid::parse_str(user_id.as_str().unwrap()).unwrap();
        let browser = access_keys::Entity::find()
            .filter(access_keys::Column::UserId.eq(user))
            .filter(access_keys::Column::SessionSource.eq("password"))
            .order_by_desc(access_keys::Column::CreatedAt)
            .one(&ctx.db).await.unwrap().unwrap();
        let mut browser: access_keys::ActiveModel = browser.into();
        let browser_expiry = (chrono::Utc::now() + chrono::Duration::seconds(60)).fixed_offset();
        browser.expires_at = Set(Some(browser_expiry));
        browser.update(&ctx.db).await.unwrap();
        let approved = authorize(&second_cookie, &different_verifier)
            .add_header("Sec-Fetch-Site", "same-origin").await;
        approved.assert_status_ok();
        let approved = approved.json::<Value>();
        let code = approved["code"].as_str().unwrap();
        let second = exchange(code, &different_verifier).await;
        second.assert_status_ok();
        let second = second.json::<Value>();
        assert!((1..=60).contains(&second["expires_in"].as_u64().unwrap()));
        let second_key = second["access_token"].as_str().unwrap();
        assert_ne!(first_key, second_key);
        identity(second_key).await.assert_status_ok();
        request.post("/auth/logout").add_header("Authorization", format!("Bearer {second_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        identity(second_key).await.assert_status(StatusCode::UNAUTHORIZED);
        let revoked = call_tool(&request, &mcp, second_key, "get_caller_identity", json!({})).await;
        assert_eq!(revoked["error"]["message"], "authentication failed");
        let pending = authorize(&second_cookie, &verifier).add_header("Sec-Fetch-Site", "same-origin").await;
        pending.assert_status_ok();
        let pending = pending.json::<Value>();
        request.post("/auth/web/logout").add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Cookie", &second_cookie).await.assert_status(StatusCode::NO_CONTENT);
        exchange(pending["code"].as_str().unwrap(), &verifier).await.assert_status(StatusCode::UNAUTHORIZED);

        // A session without a recorded source cannot sign out.
        let legacy = request.post("/auth/tenant/login")
            .json(&json!({"tenant_id":tenant_id,"user_name":member["user_name"],"password":member["password"]}))
            .await.json::<Value>()["access_key"].as_str().unwrap().to_owned();
        let row = access_keys::Entity::find().filter(access_keys::Column::UserId.eq(user))
            .filter(access_keys::Column::Kind.eq("temporary"))
            .order_by_desc(access_keys::Column::CreatedAt).one(&ctx.db).await.unwrap().unwrap();
        let mut row: access_keys::ActiveModel = row.into();
        row.session_source = Set(None);
        row.update(&ctx.db).await.unwrap();
        request.post("/auth/logout").add_header("Authorization", format!("Bearer {legacy}"))
            .await.assert_status(StatusCode::UNAUTHORIZED);
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {legacy}"))
            .await.assert_status_ok();
    }).await;
}

/// A configured client list restricts the redirect host on top of dynamic registration.
#[tokio::test]
async fn a_client_list_restricts_the_redirect_host() {
    use serde_json::{Value, json};

    let redirect = "http://127.0.0.1:8765/callback";
    let overrides = [(
        "settings.mcp.oauth",
        json!({
            "origin": "https://yorishiro.example",
            "clients": [{"name": "claude", "url": redirect}]
        }),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        let register = |uri: &str| request.post("/auth/mcp/register").json(&json!({
            "redirect_uris": [uri], "token_endpoint_auth_method": "none"
        }));
        let listed = register(redirect).await;
        listed.assert_status(StatusCode::CREATED);
        let listed = listed.json::<Value>()["client_id"].as_str().unwrap().to_owned();
        let other = "https://evil.example/callback";
        let unlisted = register(other).await;
        unlisted.assert_status(StatusCode::CREATED);
        let unlisted = unlisted.json::<Value>()["client_id"].as_str().unwrap().to_owned();

        let authorize = |client: &str, uri: &str| format!(
            "/auth/mcp/authorize?response_type=code&client_id={client}&redirect_uri={uri}&code_challenge=abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG&code_challenge_method=S256"
        );
        request.get(&authorize(&listed, redirect)).await.assert_status_ok();
        request.get(&authorize(&unlisted, other)).await.assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn mcp_dynamic_registration_registers_public_clients() {
    use serde_json::{Value, json};

    let overrides = [(
        "settings.mcp.oauth",
        json!({
            "origin":"https://yorishiro.example"
        }),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        let metadata = request.get("/.well-known/oauth-authorization-server").await;
        metadata.assert_status_ok();
        assert_eq!(
            metadata.json::<Value>()["registration_endpoint"],
            "https://yorishiro.example/auth/mcp/register"
        );
        request.post("/auth/mcp/register").json(&json!({
            "redirect_uris":["http://127.0.0.1:8765/callback"], "token_endpoint_auth_method":"none"
        })).await.assert_status(StatusCode::CREATED);
    })
    .await;
}

#[tokio::test]
async fn rest_oauth_connects_and_renews_without_a_long_term_key() {
    use crate::controllers::mcp::{call_tool, initialize_with_bearer};
    use crate::requests::fixtures::{TenantArgs, TestTenant, create_member};
    use aws_lc_rs::digest::{SHA256, digest};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys;

    let redirect = "http://127.0.0.1:8765/callback";
    let overrides = [
        ("settings.rate_limit.auth_max_requests", json!(40)),
        (
            "settings.mcp.oauth",
            json!({"origin":"https://yorishiro.example"}),
        ),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user = create_member(&request, &ctx, tenant.tenant_id, "rest-oauth").await;
        let registered = request.post("/auth/rest/register").json(&json!({
            "redirect_uris":[redirect], "token_endpoint_auth_method":"none"
        })).await;
        registered.assert_status(StatusCode::CREATED);
        let registered = registered.json::<Value>();
        let client = registered["client_id"].as_str().unwrap();
        let verifier = URL_SAFE_NO_PAD.encode([12; 32]);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        request.get(&format!("/auth/rest/authorize?response_type=code&client_id={client}&redirect_uri={redirect}&code_challenge_method=S256&code_challenge={challenge}"))
            .await.assert_status_ok();
        let authorize = || async {
            let login = request.post("/auth/web/tenant/login").add_header("Sec-Fetch-Site", "same-origin")
                .json(&json!({"tenant_id":tenant.tenant_id,"user_name":user.user_name,"password":"hunter2-hunter2"})).await;
            login.assert_status_ok();
            let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
            let approved = request.post("/auth/rest/approve")
                .add_header("Cookie", cookie).add_header("Sec-Fetch-Site", "same-origin")
                .json(&json!({"client_id":client,"redirect_uri":redirect,"code_challenge":challenge,"user_id":user.id})).await;
            approved.assert_status_ok();
            let body = approved.json::<Value>();
            reqwest::Url::parse(body["redirect"].as_str().unwrap()).unwrap()
                .query_pairs().find(|(name, _)| name == "code").unwrap().1.into_owned()
        };
        let redeem = |audience: &str, code: &str| request.post(&format!("/auth/{audience}/token")).form(&[
            ("grant_type","authorization_code"),("client_id",client),("redirect_uri",redirect),
            ("code",code),("code_verifier",&verifier),
        ]);
        let refresh = |audience: &str, token: &str| request.post(&format!("/auth/{audience}/token")).form(&[
            ("grant_type","refresh_token"),("client_id",client),("refresh_token",token),
        ]);
        let code = authorize().await;
        redeem("mcp", &code).await.assert_status(StatusCode::BAD_REQUEST);
        let first = redeem("rest", &code).await;
        first.assert_status_ok();
        let first = first.json::<Value>();
        let access = first["access_token"].as_str().unwrap();
        assert!(access.starts_with("YSIA"));
        let rest = |token: &str| request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {token}"));
        assert_eq!(rest(access).await.json::<Value>()["user_id"], user.id.to_string());
        let mcp = initialize_with_bearer(&request, access).await;
        let accepted = call_tool(&request, &mcp, access, "get_caller_identity", json!({})).await;
        assert!(accepted.get("error").is_none(), "{accepted}");
        let token = first["refresh_token"].as_str().unwrap();
        refresh("mcp", token).await.assert_status(StatusCode::BAD_REQUEST);
        let next = refresh("rest", token).await;
        next.assert_status_ok();
        let next = next.json::<Value>();
        assert_ne!(first["access_token"], next["access_token"]);
        assert_ne!(first["refresh_token"], next["refresh_token"]);
        rest(next["access_token"].as_str().unwrap()).await.assert_status_ok();
        // A refresh close to expiry gets a session no longer than the refresh token's remainder.
        for row in access_keys::Entity::find().all(&ctx.db).await.unwrap().into_iter()
            .filter(|key| key.kind == "mcp_refresh" && key.revoked_at.is_none())
        {
            let mut key: access_keys::ActiveModel = row.into();
            key.expires_at = Set(Some((chrono::Utc::now() + chrono::Duration::seconds(30)).fixed_offset()));
            key.update(&ctx.db).await.unwrap();
        }
        let near = refresh("rest", next["refresh_token"].as_str().unwrap()).await;
        near.assert_status_ok();
        let near = near.json::<Value>();
        assert!(near["expires_in"].as_u64().unwrap() <= 30, "{near}");
        for row in access_keys::Entity::find().all(&ctx.db).await.unwrap().into_iter()
            .filter(|key| key.kind == "mcp_refresh" && key.revoked_at.is_none())
        {
            let mut key: access_keys::ActiveModel = row.into();
            key.expires_at = Set(Some((chrono::Utc::now() - chrono::Duration::seconds(1)).fixed_offset()));
            key.update(&ctx.db).await.unwrap();
        }
        refresh("rest", near["refresh_token"].as_str().unwrap()).await.assert_status(StatusCode::BAD_REQUEST);
        let signed_in = redeem("rest", &authorize().await).await;
        signed_in.assert_status_ok();
        let signed_in = signed_in.json::<Value>();
        request.post("/auth/logout").add_header("Authorization", format!("Bearer {}", signed_in["access_token"].as_str().unwrap()))
            .await.assert_status(StatusCode::NO_CONTENT);
        refresh("rest", signed_in["refresh_token"].as_str().unwrap()).await.assert_status(StatusCode::BAD_REQUEST);
    }).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario walks discovery, registration, authorization, use, expiry and sign-out"
)]
async fn mcp_clients_authorize_with_oauth_pkce_and_hold_mcp_only_sessions() {
    use crate::controllers::mcp::{call_tool, initialize_with_bearer, tool_result_json};
    use aws_lc_rs::digest::{SHA256, digest};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys;

    let redirect = "http://127.0.0.1:8765/callback";
    let overrides = [
        ("settings.rate_limit.auth_max_requests", json!(60)),
        (
            "settings.mcp.oauth",
            json!({"origin":"https://yorishiro.example"}),
        ),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let root = json!({"email":"oauth-root@example.com","password":"oauth-root-password"});
        let signup = request.post("/auth/signup").json(&root).await;
        signup.assert_status(StatusCode::CREATED);
        let tenant_id = signup.json::<Value>()["tenant_id"].clone();
        let root_login = request.post("/auth/web/root/login")
            .add_header("Sec-Fetch-Site", "same-origin").json(&root).await;
        let cookie = |headers: &axum::http::HeaderMap| {
            headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned()
        };
        let member = json!({"user_name":"oauth-member","password":"oauth-member-password"});
        let created = request.post("/api/users").add_header("Cookie", cookie(root_login.headers()))
            .add_header("Sec-Fetch-Site", "same-origin").json(&member).await;
        created.assert_status(StatusCode::CREATED);
        let user_id = created.json::<Value>()["user_id"].clone();

        let resource = request.get("/.well-known/oauth-protected-resource").await.json::<Value>();
        assert_eq!(resource["resource"], "https://yorishiro.example/mcp");
        let server = request.get("/.well-known/oauth-authorization-server").await.json::<Value>();
        assert_eq!(server["token_endpoint"], "https://yorishiro.example/auth/mcp/token");
        assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(server["registration_endpoint"], "https://yorishiro.example/auth/mcp/register");
        let register = |uri: &str| request.post("/auth/mcp/register").json(&json!({
            "redirect_uris":[uri], "token_endpoint_auth_method":"none"
        }));
        let rejected = register("http://client.example/callback").await;
        rejected.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(rejected.json::<Value>()["error"], "invalid_redirect_uri");
        let refresh_only = request.post("/auth/mcp/register").json(&json!({
            "redirect_uris":[redirect], "token_endpoint_auth_method":"none", "grant_types":["refresh_token"]
        })).await;
        refresh_only.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(refresh_only.json::<Value>()["error"], "invalid_client_metadata");
        let other = request.post("/auth/mcp/register").json(&json!({
            "redirect_uris":[redirect], "token_endpoint_auth_method":"none", "grant_types":["authorization_code","refresh_token"]
        })).await;
        other.assert_status(StatusCode::CREATED);
        let other_client = other.json::<Value>()["client_id"].as_str().unwrap().to_owned();
        let registered = register(redirect).await;
        registered.assert_status(StatusCode::CREATED);
        let registered = registered.json::<Value>();
        assert!(registered.get("client_secret").is_none());
        let dynamic_client = registered["client_id"].as_str().unwrap();

        let verifier = URL_SAFE_NO_PAD.encode([41; 32]);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        let query = |client: &str, uri: &str| format!(
            "/auth/mcp/authorize?response_type=code&client_id={client}&redirect_uri={uri}&code_challenge={challenge}&code_challenge_method=S256&state=xyz");
        let page = request.get(&query(dynamic_client, redirect)).await;
        page.assert_status_ok();
        assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));
        request.get("/auth/mcp/authorize.js").await.assert_status_ok();
        request.get(&query("other-client", redirect)).await.assert_status(StatusCode::UNAUTHORIZED);
        request.get(&query(dynamic_client, "http://127.0.0.1:1/evil")).await.assert_status(StatusCode::UNAUTHORIZED);
        {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            use yorishiro::models::_entities::api_events::{Column, Entity};
            let events = Entity::find()
                .filter(Column::EventName.eq("GET /auth/mcp/authorize"))
                .all(&ctx.db).await.unwrap();
            assert!(events.iter().any(|event| event.resources.as_array().unwrap().contains(
                &json!({"detail":{"redirect_check":"uri_mismatch"}})
            )));
            for event in events {
                assert_eq!(event.request_parameters, json!({}));
                let details = event.resources.to_string();
                for private in [dynamic_client, challenge.as_str(), "evil", "xyz"] {
                    assert!(!details.contains(private));
                }
            }
        }
        // A validated client and redirect receive authorization errors, with state, through the redirect.
        let unsupported = request.get(&format!(
            "/auth/mcp/authorize?response_type=token&client_id={dynamic_client}&redirect_uri={redirect}&code_challenge={challenge}&code_challenge_method=S256&state=xyz")).await;
        unsupported.assert_status(StatusCode::FOUND);
        let location = unsupported.headers()["location"].to_str().unwrap();
        assert!(location.starts_with(redirect), "{location}");
        assert!(location.contains("error=unsupported_response_type") && location.contains("state=xyz"), "{location}");
        // RFC 8707: a resource on another server is refused through the validated redirect.
        let foreign = request.get(&format!("{}&resource=https%3A%2F%2Fevil.example%2Fmcp", query(dynamic_client, redirect))).await;
        foreign.assert_status(StatusCode::FOUND);
        let location = foreign.headers()["location"].to_str().unwrap();
        assert!(location.starts_with(redirect) && location.contains("error=invalid_target"), "{location}");

        let login = request.post("/auth/web/tenant/login").add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"tenant_id":tenant_id,"user_name":member["user_name"],"password":member["password"]})).await;
        login.assert_status_ok();
        let session = cookie(login.headers());
        let approve = |client: &str, uri: &str| request.post("/auth/mcp/approve")
            .add_header("Cookie", &session).add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"client_id":client,"redirect_uri":uri,"code_challenge":challenge,"state":"xyz","user_id":user_id}));
        approve(dynamic_client, "http://127.0.0.1:1/evil").await.assert_status(StatusCode::UNAUTHORIZED);
        request.post("/auth/mcp/approve").add_header("Cookie", &session)
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"client_id":dynamic_client,"redirect_uri":redirect,"code_challenge":challenge,"state":"xyz","user_id":uuid::Uuid::new_v4()}))
            .await.assert_status(StatusCode::UNAUTHORIZED);
        let approved = approve(dynamic_client, redirect).await;
        approved.assert_status_ok();
        let location = reqwest::Url::parse(approved.json::<Value>()["redirect"].as_str().unwrap()).unwrap();
        let pairs: std::collections::HashMap<_, _> = location.query_pairs().into_owned().collect();
        assert_eq!(pairs["state"], "xyz");
        assert!(location.as_str().starts_with(redirect));
        let code = pairs["code"].clone();

        let token_for = |client: &str, code: &str, verifier: &str, uri: &str| request.post("/auth/mcp/token").form(&[
            ("grant_type","authorization_code"),("code",code),("code_verifier",verifier),
            ("client_id",client),("redirect_uri",uri)]);
        let token = |code: &str, verifier: &str, uri: &str| token_for(dynamic_client, code, verifier, uri);
        token(&code, &URL_SAFE_NO_PAD.encode([42; 32]), redirect).await.assert_status(StatusCode::BAD_REQUEST);
        token(&code, &verifier, "http://127.0.0.1:1/evil").await.assert_status(StatusCode::BAD_REQUEST);
        let unsupported_grant = request.post("/auth/mcp/token").form(&[
            ("grant_type","password"),("client_id",dynamic_client)]).await;
        unsupported_grant.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(unsupported_grant.json::<Value>()["error"], "unsupported_grant_type");
        let grant = |refresh: &str, client: &str| request.post("/auth/mcp/token").form(&[
            ("grant_type","refresh_token"),("refresh_token",refresh),("client_id",client)]);
        let unknown = grant(&"a".repeat(48), dynamic_client).await;
        unknown.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(unknown.json::<Value>()["error"], "invalid_grant");
        let issued = token(&code, &verifier, redirect).await;
        issued.assert_status_ok();
        assert_eq!(issued.headers()["cache-control"], "no-store");
        let issued = issued.json::<Value>();
        assert_eq!(issued["token_type"], "Bearer");
        assert_eq!(issued["expires_in"], 900);
        token(&code, &verifier, redirect).await.assert_status(StatusCode::BAD_REQUEST);
        let access = issued["access_token"].as_str().unwrap();
        assert!(access.starts_with("YSIA"));

        let challenge_response = request.post("/mcp").json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"})).await;
        challenge_response.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(
            challenge_response.headers()["www-authenticate"],
            "Bearer resource_metadata=\"https://yorishiro.example/.well-known/oauth-protected-resource/mcp\""
        );
        let mcp = initialize_with_bearer(&request, access).await;
        let caller = call_tool(&request, &mcp, access, "get_caller_identity", json!({})).await;
        assert_eq!(tool_result_json(&caller)["user_id"], user_id);
        // Only the MCP bridge may present a resource-bound token to REST.
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {access}"))
            .await.assert_status(StatusCode::UNAUTHORIZED);

        let row = access_keys::Entity::find().all(&ctx.db).await.unwrap().into_iter()
            .find(|row| row.session_source.as_deref() == Some("mcp_oauth")).unwrap();
        assert_eq!(row.session_source.as_deref(), Some("mcp_oauth"));
        let browser = access_keys::Entity::find_by_id(row.session_issuer_key_id.unwrap())
            .one(&ctx.db).await.unwrap().unwrap();
        let refresh = access_keys::Entity::find().all(&ctx.db).await.unwrap().into_iter()
            .find(|key| key.kind == "mcp_refresh" && key.session_issuer_key_id == Some(row.id))
            .unwrap();
        assert!(row.expires_at.unwrap() <= refresh.expires_at.unwrap());
        assert_eq!(refresh.expires_at.unwrap(), browser.expires_at.unwrap());
        let mut expired: access_keys::ActiveModel = row.into();
        expired.expires_at = Set(Some((chrono::Utc::now() - chrono::Duration::seconds(1)).fixed_offset()));
        expired.update(&ctx.db).await.unwrap();
        // An expired token gets the OAuth challenge (401), not a JSON-RPC error inside a 200.
        let expired = request.post("/mcp").add_header("Authorization", format!("Bearer {access}"))
            .json(&json!({"jsonrpc":"2.0","id":9,"method":"initialize"})).await;
        expired.assert_status(StatusCode::UNAUTHORIZED);
        assert!(expired.headers()["www-authenticate"].to_str().unwrap().starts_with("Bearer resource_metadata="));

        // Re-authorize, then sign out of just this MCP session.
        request.get(&query(dynamic_client, redirect)).await.assert_status_ok();
        approve(dynamic_client, "http://127.0.0.1:8765/other").await.assert_status(StatusCode::UNAUTHORIZED);
        let again = approve(dynamic_client, redirect).await.json::<Value>();
        let again = reqwest::Url::parse(again["redirect"].as_str().unwrap()).unwrap()
            .query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();
        token_for(&other_client, &again, &verifier, redirect).await.assert_status(StatusCode::BAD_REQUEST);
        let second = token_for(dynamic_client, &again, &verifier, redirect).await.json::<Value>();
        let second = second["access_token"].as_str().unwrap();
        assert_ne!(second, access);
        let ok = call_tool(&request, &mcp, second, "get_caller_identity", json!({})).await;
        assert_eq!(tool_result_json(&ok)["user_id"], user_id);
        request.post("/auth/logout").add_header("Authorization", format!("Bearer {second}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        let revoked = request.post("/mcp").add_header("MCP-Session-Id", &mcp)
            .add_header("Authorization", format!("Bearer {second}"))
            .json(&json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"get_caller_identity","arguments":{}}})).await;
        revoked.assert_status(StatusCode::UNAUTHORIZED);

        // Refresh tokens rotate, belong to one client, and revoke what they issued when reused.
        let fresh_code = || async {
            let value = approve(dynamic_client, redirect).await.json::<Value>();
            reqwest::Url::parse(value["redirect"].as_str().unwrap()).unwrap()
                .query_pairs().find(|(key, _)| key == "code").unwrap().1.into_owned()
        };
        let first = token(&fresh_code().await, &verifier, redirect).await.json::<Value>();
        let first_refresh = first["refresh_token"].as_str().unwrap().to_owned();
        grant(&first_refresh, &other_client).await.assert_status(StatusCode::BAD_REQUEST);
        let rotated = grant(&first_refresh, dynamic_client).await;
        rotated.assert_status_ok();
        let rotated = rotated.json::<Value>();
        let rotated_access = rotated["access_token"].as_str().unwrap();
        let rotated_refresh = rotated["refresh_token"].as_str().unwrap();
        assert!(rotated_access.starts_with("YSIA") && rotated_access != first["access_token"].as_str().unwrap());
        assert_ne!(rotated_refresh, first_refresh);
        let live = call_tool(&request, &mcp, rotated_access, "get_caller_identity", json!({})).await;
        assert_eq!(tool_result_json(&live)["user_id"], user_id);
        // Reusing a spent token revokes everything issued from it.
        grant(&first_refresh, dynamic_client).await.assert_status(StatusCode::BAD_REQUEST);
        grant(rotated_refresh, dynamic_client).await.assert_status(StatusCode::BAD_REQUEST);
        request.post("/mcp").add_header("Authorization", format!("Bearer {rotated_access}"))
            .json(&json!({"jsonrpc":"2.0","id":11,"method":"initialize"}))
            .await.assert_status(StatusCode::UNAUTHORIZED);
        // Signing out after a refresh still signs out and stops renewal.
        let before = token(&fresh_code().await, &verifier, redirect).await.json::<Value>();
        let renewed = grant(before["refresh_token"].as_str().unwrap(), dynamic_client).await.json::<Value>();
        request.post("/auth/logout").add_header("Authorization", format!("Bearer {}", renewed["access_token"].as_str().unwrap()))
            .await.assert_status(StatusCode::NO_CONTENT);
        grant(renewed["refresh_token"].as_str().unwrap(), dynamic_client).await.assert_status(StatusCode::BAD_REQUEST);
        // A refresh near its expiry returns the access token's real lifetime.
        let near = token(&fresh_code().await, &verifier, redirect).await.json::<Value>();
        for row in access_keys::Entity::find().all(&ctx.db).await.unwrap().into_iter().filter(|row| row.kind == "mcp_refresh" && row.revoked_at.is_none()) {
            let mut active: access_keys::ActiveModel = row.into();
            active.expires_at = Set(Some((chrono::Utc::now() + chrono::Duration::seconds(60)).fixed_offset()));
            active.update(&ctx.db).await.unwrap();
        }
        let short = grant(near["refresh_token"].as_str().unwrap(), dynamic_client).await.json::<Value>();
        assert!(short["expires_in"].as_u64().unwrap() <= 60, "{short}");
        // Signing out stops the session from being renewed.
        let signed_in = token(&fresh_code().await, &verifier, redirect).await.json::<Value>();
        let renewable = signed_in["refresh_token"].as_str().unwrap();
        request.post("/auth/logout").add_header("Authorization", format!("Bearer {}", signed_in["access_token"].as_str().unwrap()))
            .await.assert_status(StatusCode::NO_CONTENT);
        grant(renewable, dynamic_client).await.assert_status(StatusCode::BAD_REQUEST);
        // A refresh token is not a key, and the key list does not show it.
        let listed = access_keys::Entity::find().all(&ctx.db).await.unwrap();
        assert!(listed.iter().all(|row| row.kind != "mcp_refresh" || row.key_prefix == "mcp-refresh"));
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {first_refresh}"))
            .await.assert_status(StatusCode::UNAUTHORIZED);
    }).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario walks the grant, both client authentication methods, and rejections"
)]
async fn mcp_token_exchanges_an_iam_key_for_a_temporary_session() {
    use crate::controllers::mcp::{call_tool, initialize_with_bearer, tool_result_json};
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use serde_json::{Value, json};

    let overrides = [(
        "settings.mcp.oauth",
        json!({"origin": "https://yorishiro.example"}),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user = create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = issue_tenant_key(&ctx, tenant.tenant_id, user).await;
        let key = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"mcp-client"}}))
            .await
            .json::<Value>();
        let pair = &key["credentials"];
        let id = pair["YORISHIRO_ACCESS_KEY_ID"].as_str().unwrap();
        let secret = pair["YORISHIRO_SECRET_ACCESS_KEY"].as_str().unwrap();

        // Discovery advertises the machine grant and both client authentication methods.
        let server = request
            .get("/.well-known/oauth-authorization-server")
            .await
            .json::<Value>();
        for (field, value) in [
            ("grant_types_supported", "client_credentials"),
            (
                "token_endpoint_auth_methods_supported",
                "client_secret_post",
            ),
            (
                "token_endpoint_auth_methods_supported",
                "client_secret_basic",
            ),
        ] {
            assert!(
                server[field]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry == value),
                "{field} should offer {value}: {server}"
            );
        }

        // client_secret_post: the key pair alone names the tenant and the principal.
        let post = request
            .post("/auth/mcp/token")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", secret),
            ])
            .await;
        post.assert_status_ok();
        let post = post.json::<Value>();
        let access = post["access_token"].as_str().unwrap();
        assert!(access.starts_with("YSIA"));
        assert!(post["refresh_token"].is_null());
        let session = initialize_with_bearer(&request, access).await;
        let caller = call_tool(&request, &session, access, "get_caller_identity", json!({})).await;
        assert_eq!(
            tool_result_json(&caller)["user_id"],
            json!(user.to_string())
        );

        // The same exchange over HTTP Basic.
        let basic = request
            .post("/auth/mcp/token")
            .add_header("Authorization", &basic_authorization(&key))
            .form(&[("grant_type", "client_credentials")])
            .await;
        basic.assert_status_ok();

        // A wrong secret is refused, not exchanged.
        let wrong = request
            .post("/auth/mcp/token")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", "wrong-secret"),
            ])
            .await;
        wrong.assert_status(StatusCode::UNAUTHORIZED);
        assert_eq!(wrong.json::<Value>()["error"], "invalid_client");

        // An unsupported scope is refused, as on /auth/token.
        let scoped = request
            .post("/auth/mcp/token")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", secret),
                ("scope", "read"),
            ])
            .await;
        scoped.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(scoped.json::<Value>()["error"], "invalid_scope");

        // RFC 8707: a resource on another server is refused; this server's own is accepted.
        let foreign = request
            .post("/auth/mcp/token")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", secret),
                ("resource", "https://evil.example/mcp"),
            ])
            .await;
        foreign.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(foreign.json::<Value>()["error"], "invalid_target");
        let own = request
            .post("/auth/mcp/token")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", secret),
                ("resource", "https://yorishiro.example/mcp"),
            ])
            .await;
        own.assert_status_ok();
        // A fragment is never a resource, even on this server.
        let fragmented = request
            .post("/auth/mcp/token")
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", secret),
                ("resource", "https://yorishiro.example/mcp#other"),
            ])
            .await;
        fragmented.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(fragmented.json::<Value>()["error"], "invalid_target");
    })
    .await;
}

#[tokio::test]
async fn mcp_resource_metadata_and_bearers_follow_the_configured_authority() {
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use serde_json::{Value, json};
    let local = "http://localhost:5150/mcp";
    let remote = "https://api.example.com/mcp";
    let overrides = [(
        "settings.mcp.oauth",
        json!({
            "origin":"https://auth.example.com", "resources":[remote,local]
        }),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let metadata = |host: &str| request.get("/.well-known/oauth-protected-resource/mcp").add_header("Host",host);
        let doc = metadata("localhost:5150").await.json::<Value>();
        assert_eq!(doc["resource"],local);
        assert_eq!(doc["authorization_servers"],json!(["https://auth.example.com"]));
        assert_eq!(metadata("api.example.com").await.json::<Value>()["resource"],remote);
        metadata("other.example.com").await.assert_status(StatusCode::BAD_REQUEST);
        let tenant = TestTenant::create(&request,&ctx,TenantArgs::default()).await;
        let user = create_iam_administrator(&request,&ctx,tenant.tenant_id).await;
        let issuer = issue_tenant_key(&ctx,tenant.tenant_id,user).await;
        let key = request.post("/api/access-keys").add_header("Authorization",format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"target"}})).await.json::<Value>();
        let exchange = |target: &str| request.post("/auth/mcp/token").add_header("Authorization",basic_authorization(&key))
            .form(&[("grant_type","client_credentials"),("resource",target)]);
        exchange("https://api.example.com/other").await.assert_status(StatusCode::BAD_REQUEST);
        let token = exchange(local).await.json::<Value>();
        let access = token["access_token"].as_str().unwrap();
        let call = |host: &str| request.post("/mcp").add_header("Host",host)
            .add_header("Authorization",format!("Bearer {access}"))
            .add_header("Accept","application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}));
        call("api.example.com").await.assert_status(StatusCode::UNAUTHORIZED);
        call("localhost:5150").await.assert_status_ok();
    }).await;
}

#[tokio::test]
async fn iam_callbacks_respect_configured_hosts_and_exact_custom_urls() {
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, create_iam_administrator, issue_tenant_key,
    };
    use serde_json::{Value, json};

    let callback = "https://connector.example/callback";
    let overrides = [(
        "settings.mcp.oauth",
        json!({
            "origin":"https://yorishiro.example",
            "clients":[{"name":"arbitrary label","url":callback}]
        }),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user = create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = issue_tenant_key(&ctx, tenant.tenant_id, user).await;
        let key = request.post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"custom"}})).await.json::<Value>();
        let id = key["credentials"]["YORISHIRO_ACCESS_KEY_ID"].as_str().unwrap();
        let page = |uri: &str| request.get(&format!(
            "/auth/mcp/authorize?response_type=code&client_id={id}&redirect_uri={uri}&code_challenge=abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG&code_challenge_method=S256"));
        page(callback).await.assert_status_ok();
        page("https://connector.example/other").await.assert_status(StatusCode::UNAUTHORIZED);
        page("https://claude.ai/api/mcp/auth_callback")
            .await.assert_status(StatusCode::UNAUTHORIZED);
    }).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario checks anonymous, invalid, cross-site, member and root sessions and the REST challenge"
)]
async fn oauth_approval_session_check_avoids_basic_challenges() {
    use crate::requests::fixtures::{TenantArgs, TestTenant, create_member, unique_email};
    use serde_json::{Value, json};

    let owner_email = unique_email("approval-owner");
    let owner_password = "approval-owner-password";
    let overrides = [
        ("settings.rate_limit.auth_max_requests", json!(60)),
        (
            "settings.mcp.oauth",
            json!({"origin":"https://yorishiro.example"}),
        ),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(
            &request,
            &ctx,
            TenantArgs {
                owner_email: owner_email.clone(),
                owner_password: owner_password.into(),
                ..TenantArgs::default()
            },
        )
        .await;
        let cookie = |headers: &axum::http::HeaderMap| {
            headers["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned()
        };

        let anonymous = request
            .get("/auth/mcp/session")
            .add_header("Sec-Fetch-Site", "same-origin")
            .await;
        anonymous.assert_status_ok();
        assert!(anonymous.headers().get("www-authenticate").is_none());
        assert_eq!(anonymous.headers()["cache-control"], "no-store");
        assert_eq!(
            anonymous.json::<Value>(),
            json!({"authenticated":false,"tenant_root":false})
        );
        let forged = request
            .get("/auth/mcp/session")
            .add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Cookie", "__Host-yorishiro-session=invalid")
            .await;
        forged.assert_status_ok();
        assert!(forged.headers().get("www-authenticate").is_none());
        assert_eq!(forged.json::<Value>()["authenticated"], false);
        let cross_site = request
            .get("/auth/mcp/session")
            .add_header("Sec-Fetch-Site", "cross-site")
            .await;
        cross_site.assert_status(StatusCode::FORBIDDEN);
        assert!(cross_site.headers().get("www-authenticate").is_none());

        let member = create_member(&request, &ctx, tenant.tenant_id, "approver").await;
        let login = request
            .post("/auth/web/tenant/login")
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({
                "tenant_id": tenant.tenant_id,
                "user_name": member.user_name,
                "password": "hunter2-hunter2",
            }))
            .await;
        login.assert_status_ok();
        let member_cookie = cookie(login.headers());
        let member_session = request
            .get("/auth/mcp/session")
            .add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Cookie", &member_cookie)
            .await;
        member_session.assert_status_ok();
        let member_session = member_session.json::<Value>();
        assert_eq!(member_session["authenticated"], true);
        assert_eq!(member_session["user_id"], member.id.to_string());
        assert_eq!(member_session["tenant_root"], false);
        assert!(
            member_session["yrn"]
                .as_str()
                .is_some_and(|yrn| !yrn.is_empty())
        );
        let malformed_workspace = request
            .get("/auth/mcp/session")
            .add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Cookie", &member_cookie)
            .add_header("x-workspace-id", "not-a-uuid")
            .await;
        malformed_workspace.assert_status_ok();
        assert!(
            malformed_workspace
                .headers()
                .get("www-authenticate")
                .is_none()
        );
        assert_eq!(
            malformed_workspace.json::<Value>(),
            json!({"authenticated":false,"tenant_root":false})
        );

        let root_login = request
            .post("/auth/web/root/login")
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"email": owner_email, "password": owner_password}))
            .await;
        root_login.assert_status_ok();
        let root_session = request
            .get("/auth/mcp/session")
            .add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Cookie", cookie(root_login.headers()))
            .await
            .json::<Value>();
        assert_eq!(root_session["authenticated"], true);
        assert_eq!(root_session["user_id"], tenant.owner_id.to_string());
        assert_eq!(root_session["tenant_root"], true);

        // REST keeps its Basic challenge for unauthenticated requests.
        let rest = request.get("/api/caller-identity").await;
        rest.assert_status(StatusCode::UNAUTHORIZED);
        assert!(
            rest.headers()
                .get_all("www-authenticate")
                .iter()
                .any(|value| value.to_str().unwrap().starts_with("Basic "))
        );
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one connection is approved, refreshed and then ended by its key"
)]
async fn iam_browser_client_requires_the_owner_and_secret() {
    use crate::requests::fixtures::{
        TenantArgs, TestTenant, attach_managed_policy, basic_authorization, create_member,
        issue_tenant_key, revoke_key,
    };
    use aws_lc_rs::digest::{SHA256, digest};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    let overrides = [
        ("settings.rate_limit.auth_max_requests", json!(60)),
        (
            "settings.mcp.oauth",
            json!({"origin":"https://yorishiro.example","clients":[]}),
        ),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user = create_member(&request, &ctx, tenant.tenant_id, "owner").await;
        attach_managed_policy(&request,&ctx,tenant.tenant_id,user.id,"AdministratorAccess").await;
        let reader = create_member(&request, &ctx, tenant.tenant_id, "reader").await;
        let issuer = issue_tenant_key(&ctx, tenant.tenant_id, user.id).await;
        let key = request.post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"browser"}})).await.json::<Value>();
        let id = key["credentials"]["YORISHIRO_ACCESS_KEY_ID"].as_str().unwrap();
        let secret = key["credentials"]["YORISHIRO_SECRET_ACCESS_KEY"].as_str().unwrap();
        let redirect = "https://claude.ai/api/mcp/auth_callback";
        let other = "https://chatgpt.com/connector/oauth/abc-123";
        let verifier = URL_SAFE_NO_PAD.encode([72; 32]);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        let page = |uri: &str| request.get(&format!(
            "/auth/mcp/authorize?response_type=code&client_id={id}&redirect_uri={uri}&code_challenge={challenge}&code_challenge_method=S256"));
        page(redirect).await.assert_status_ok();
        page(other).await.assert_status_ok();
        page("https://chatgpt.com/connector_platform_oauth_redirect").await.assert_status_ok();
        page(&format!("{other}/extra")).await.assert_status(StatusCode::UNAUTHORIZED);
        page(&format!("{redirect}/other")).await.assert_status(StatusCode::UNAUTHORIZED);
        let login = |name: &str| request.post("/auth/web/tenant/login")
            .add_header("Sec-Fetch-Site","same-origin")
            .json(&json!({"tenant_id":tenant.tenant_id,"user_name":name,"password":"hunter2-hunter2"}));
        let approve = |cookie: &str, actor: uuid::Uuid| request.post("/auth/mcp/approve")
            .add_header("Cookie",cookie).add_header("Sec-Fetch-Site","same-origin")
            .json(&json!({"user_id":actor,"client_id":id,"redirect_uri":redirect,"code_challenge":challenge}));
        let cookie = |headers: &axum::http::HeaderMap| headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        approve(&cookie(login(&reader.user_name).await.headers()),reader.id).await.assert_status(StatusCode::UNAUTHORIZED);
        let approved = approve(&cookie(login(&user.user_name).await.headers()),user.id).await;
        approved.assert_status_ok();
        let code = reqwest::Url::parse(approved.json::<Value>()["redirect"].as_str().unwrap()).unwrap()
            .query_pairs().find(|(k,_)| k == "code").unwrap().1.into_owned();
        let exchange = |password: &str, uri: &str| request.post("/auth/mcp/token").form(&[
            ("grant_type","authorization_code"),("client_id",id),("client_secret",password),
            ("code",&code),("code_verifier",&verifier),("redirect_uri",uri)]);
        exchange("wrong",redirect).await.assert_status(StatusCode::UNAUTHORIZED);
        exchange(secret,other).await.assert_status(StatusCode::BAD_REQUEST);
        let token = exchange(secret,redirect).await;
        token.assert_status_ok();
        exchange(secret,redirect).await.assert_status(StatusCode::BAD_REQUEST);
        let refresh = |value: &str| request.post("/auth/mcp/token")
            .add_header("Authorization",basic_authorization(&key))
            .form(&[("grant_type","refresh_token"),("refresh_token",value)]);
        let next = refresh(token.json::<Value>()["refresh_token"].as_str().unwrap()).await;
        next.assert_status_ok();
        let next = next.json::<Value>();
        let rotated = next["refresh_token"].as_str().unwrap();
        request.post("/auth/mcp/token")
            .add_header("Authorization",basic_authorization(&key))
            .form(&[("grant_type","refresh_token"),("refresh_token",rotated),("resource","https://other.example.com/mcp")])
            .await.assert_status(StatusCode::BAD_REQUEST);
        let with_uri = |uri: &str| request.post("/auth/mcp/token")
            .add_header("Authorization", basic_authorization(&key))
            .form(&[("grant_type","refresh_token"),("refresh_token",rotated),("redirect_uri",uri)]);
        with_uri(other).await.assert_status(StatusCode::BAD_REQUEST);
        let next = with_uri(redirect).await;
        next.assert_status_ok();
        let key_id: uuid::Uuid = key["access_key_id"].as_str().unwrap().parse().unwrap();
        {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            use yorishiro::models::_entities::access_keys::{Column, Entity as Keys};
            // The connection lives as long as its long-term key, and hangs off that key rather than the sign-in.
            let db = &ctx.db;
            let live = || {
                Keys::find()
                    .filter(Column::Kind.eq("mcp_refresh"))
                    .filter(Column::RevokedAt.is_null())
                    .all(db)
            };
            let refreshes = live().await.unwrap();
            assert_eq!(refreshes.len(), 1);
            assert!(refreshes[0].expires_at.is_none(), "no expiry of its own");
            let mut ancestor = refreshes[0].session_issuer_key_id.unwrap();
            let mut session = ancestor;
            while ancestor != key_id {
                session = ancestor;
                ancestor = Keys::find_by_id(ancestor).one(&ctx.db).await.unwrap().unwrap()
                    .session_issuer_key_id.expect("every link names its issuer");
            }
            assert_eq!(refreshes[0].oauth_key_id, Some(key_id));
            // Cleaning up an expired link in the chain does not detach what the key must still end.
            Keys::delete_by_id(session).exec(&ctx.db).await.unwrap();
            // Disabling the key ends what it issued at once.
            request.patch(&format!("/api/access-keys/{key_id}"))
                .add_header("Authorization", format!("Bearer {issuer}"))
                .json(&json!({"enabled":false})).await.assert_status_ok();
            assert_eq!(live().await.unwrap().len(), 0);
            // Enabling the key again does not bring the connection back.
            request.patch(&format!("/api/access-keys/{key_id}"))
                .add_header("Authorization", format!("Bearer {issuer}"))
                .json(&json!({"enabled":true})).await.assert_status_ok();
            refresh(next.json::<Value>()["refresh_token"].as_str().unwrap()).await
                .assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(Keys::find().filter(Column::OauthKeyId.eq(key_id)).all(db).await.unwrap().len(), 0);
            assert!(Keys::find_by_id(session).one(&ctx.db).await.unwrap().is_none());
        }
        revoke_key(&ctx,key_id).await;
        refresh(next.json::<Value>()["refresh_token"].as_str().unwrap()).await.assert_status(StatusCode::UNAUTHORIZED);
        page(redirect).await.assert_status(StatusCode::UNAUTHORIZED);
    }).await;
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
        assert_eq!(login["expires_in"], 3_600);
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
