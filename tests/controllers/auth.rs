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
        TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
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
        // The parts are the same session, split the way a Signature Version 4 client takes credentials.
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
        let mcp = initialize(&request, &tenant.api_key).await;
        let caller = call_tool(
            &request,
            &mcp,
            access_token,
            "get_caller_identity",
            json!({}),
        )
        .await;
        assert_eq!(tool_result_json(&caller), identity.json::<Value>());
        let created = request
            .post("/api/access-keys")
            .add_header("Authorization", &bearer)
            .json(&json!({"resource_tags":{"Name":"outlives-exchange"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        assert!(created.json::<Value>()["expires_at"].is_null());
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
        let key_id = crate::requests::fixtures::uuid(&key["access_key_id"]);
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
async fn exchanged_tokens_follow_user_state_independently_of_the_issuing_key() {
    use crate::requests::fixtures::{
        TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use serde_json::{Value, json};
    use yorishiro::models::_entities::access_keys::{Column, Entity};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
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
        let key_id: uuid::Uuid = crate::requests::fixtures::uuid(&key["access_key_id"]);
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
        // Disabling or deleting the long-term key stops new exchanges; sessions already issued run to their expiry.
        let child_identity = || {
            request
                .get("/api/caller-identity")
                .add_header("Authorization", &bearer)
        };
        child_identity().await.assert_status_ok();
        exchange().await.assert_status(StatusCode::UNAUTHORIZED);
        request
            .delete(&key_path)
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        child_identity().await.assert_status_ok();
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
    use crate::requests::fixtures::{TestTenant, create_member, issue_tenant_key};
    use sea_orm::EntityTrait;
    use serde_json::{Value, json};
    use yorishiro::models::access_keys::Entity;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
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
        let session_id: uuid::Uuid = crate::requests::fixtures::uuid(&first["access_key_id"]);
        let row = Entity::find_by_id(session_id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(row.session_source.as_deref(), Some("password"));
        assert_eq!(row.session_issuer_key_id, None);
        let first = format!("Bearer {}", first["access_key"].as_str().unwrap());
        let second = format!("Bearer {}", second["access_key"].as_str().unwrap());
        // A temporary key with no recorded source is a direct sign-in too, as SSO and setup issue.
        let sourceless = format!("Bearer {}", issue_tenant_key(&ctx, tenant.tenant_id, member.id).await);
        let logout = |auth: &str| request.post("/auth/logout").add_header("Authorization", auth);
        let identity = |auth: &str| request.get("/api/caller-identity").add_header("Authorization", auth);
        logout(&sourceless).await.assert_status(StatusCode::NO_CONTENT);
        identity(&sourceless).await.assert_status(StatusCode::UNAUTHORIZED);
        identity(&first).await.assert_status_ok();
        logout(&first).await.assert_status(StatusCode::NO_CONTENT);
        identity(&first).await.assert_status(StatusCode::UNAUTHORIZED);
        logout(&first).await.assert_status(StatusCode::UNAUTHORIZED);
        identity(&second).await.assert_status_ok();
    }).await;
}
#[tokio::test]
async fn a_password_session_uses_the_configured_lifetime_and_can_be_shortened() {
    use crate::requests::fixtures::{TestTenant, issue_tenant_key};
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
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

        // The root approves its own client the same way.
        let root_id = request.get("/api/caller-identity").add_header("Cookie", &root_cookie)
            .add_header("Sec-Fetch-Site", "same-origin").await.json::<Value>()["user_id"].clone();
        let root_verifier = URL_SAFE_NO_PAD.encode([53; 32]);
        let approved = request.post("/auth/cli/approve").add_header("Cookie", &root_cookie)
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({"challenge":URL_SAFE_NO_PAD.encode(digest(&SHA256, root_verifier.as_bytes())),"user_id":root_id}))
            .await;
        approved.assert_status_ok();
        let session = exchange(approved.json::<Value>()["code"].as_str().unwrap(), &root_verifier).await;
        session.assert_status_ok();
        let identity = request.get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {}", session.json::<Value>()["access_token"].as_str().unwrap()))
            .await.json::<Value>();
        assert_eq!(identity["tenant_root"], true);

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
        let mcp = initialize(&request, first_key).await;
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
        request.post("/mcp").add_header("MCP-Session-Id", &mcp)
            .add_header("Authorization", format!("Bearer {second_key}"))
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_caller_identity","arguments":{}}}))
            .await.assert_status(StatusCode::UNAUTHORIZED);
        let pending = authorize(&second_cookie, &verifier).add_header("Sec-Fetch-Site", "same-origin").await;
        pending.assert_status_ok();
        let pending = pending.json::<Value>();
        request.post("/auth/web/logout").add_header("Sec-Fetch-Site", "same-origin")
            .add_header("Cookie", &second_cookie).await.assert_status(StatusCode::NO_CONTENT);
        exchange(pending["code"].as_str().unwrap(), &verifier).await.assert_status(StatusCode::UNAUTHORIZED);

        // A temporary session without a recorded source, as SSO and setup issue, signs out too.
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
            .await.assert_status(StatusCode::NO_CONTENT);
        request.get("/api/caller-identity").add_header("Authorization", format!("Bearer {legacy}"))
            .await.assert_status(StatusCode::UNAUTHORIZED);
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
