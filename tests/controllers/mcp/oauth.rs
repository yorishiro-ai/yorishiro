use crate::requests::boot_request_with;
use axum::http::StatusCode;
use yorishiro::App;

/// An exclusive client list restricts redirects on top of dynamic registration.
#[tokio::test]
async fn an_exclusive_client_list_restricts_the_redirect() {
    use serde_json::{Value, json};

    let redirect = "http://127.0.0.1:8765/callback";
    let overrides = [(
        "settings.mcp.oauth",
        json!({
            "origin": "https://yorishiro.example",
            "clients_exclusive": true,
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
    use crate::controllers::mcp::{call_tool, initialize_with_bearer, tool_result_json};
    use crate::requests::fixtures::{TestTenant, create_member};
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
        let tenant = TestTenant::new(&request, &ctx).await;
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
        assert_eq!(tool_result_json(&accepted)["user_id"], user.id.to_string());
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
            // No tenant can be resolved for an unregistered redirect, so it goes to the log only.
            assert_eq!(events, Vec::new());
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
        TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
    };
    use serde_json::{Value, json};

    let overrides = [(
        "settings.mcp.oauth",
        json!({"origin": "https://yorishiro.example"}),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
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
        TestTenant, basic_authorization, create_iam_administrator, issue_tenant_key,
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
        let tenant = TestTenant::new(&request, &ctx).await;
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
async fn an_exclusive_list_drops_the_built_in_iam_callbacks() {
    use crate::requests::fixtures::{TestTenant, create_iam_administrator, issue_tenant_key};
    use serde_json::{Value, json};

    let callback = "https://connector.example/callback";
    let overrides = [(
        "settings.mcp.oauth",
        json!({
            "origin":"https://yorishiro.example",
            "clients_exclusive":true,
            "clients":[{"name":"arbitrary label","url":callback}]
        }),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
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

/// Returns whether the authorization page opens for each redirect, for an IAM client and for a dynamically registered one.
#[expect(
    clippy::future_not_send,
    reason = "the request harness is awaited on the test's own thread"
)]
async fn assert_callbacks(exclusive: bool, clients: &[&str], expected: &[(&str, bool)]) {
    use crate::requests::fixtures::{TestTenant, create_iam_administrator, issue_tenant_key};
    use serde_json::{Value, json};

    let clients: Vec<_> = clients
        .iter()
        .map(|url| json!({"name":"entry","url":url}))
        .collect();
    let overrides = [
        ("settings.rate_limit.auth_max_requests", json!(60)),
        (
            "settings.mcp.oauth",
            json!({"origin":"https://yorishiro.example","clients_exclusive":exclusive,"clients":clients}),
        ),
    ];
    let expected: Vec<(String, bool)> = expected
        .iter()
        .map(|(uri, allowed)| ((*uri).to_owned(), *allowed))
        .collect();
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let user = create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = issue_tenant_key(&ctx, tenant.tenant_id, user).await;
        let key = request.post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {issuer}"))
            .json(&json!({"resource_tags":{"Name":"callbacks"}})).await.json::<Value>();
        let iam = key["credentials"]["YORISHIRO_ACCESS_KEY_ID"].as_str().unwrap();
        for (uri, allowed) in &expected {
            let registered = request.post("/auth/mcp/register")
                .json(&json!({"redirect_uris":[uri], "token_endpoint_auth_method":"none"}))
                .await;
            registered.assert_status(StatusCode::CREATED);
            let registered = registered.json::<Value>()["client_id"].as_str().unwrap().to_owned();
            // A dynamic client is limited only by an exclusive list: it registers its own redirect.
            for (client, allowed) in [(iam, *allowed), (registered.as_str(), *allowed || !exclusive)] {
                let page = request.get(&format!(
                    "/auth/mcp/authorize?response_type=code&client_id={client}&redirect_uri={uri}&code_challenge=abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG&code_challenge_method=S256")).await;
                let status = if allowed { StatusCode::OK } else { StatusCode::UNAUTHORIZED };
                assert_eq!(page.status_code(), status, "{client} {uri}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn configured_callbacks_add_to_the_built_in_ones() {
    assert_callbacks(
        false,
        &["https://connector.example/callback"],
        &[
            ("https://connector.example/callback", true),
            ("https://claude.ai/api/mcp/auth_callback", true),
            ("https://chatgpt.com/connector/oauth/abc-123", true),
            ("http://127.0.0.1:52817/callback", true),
            ("http://localhost:8080/callback", true),
            ("http://[::1]:3000/mcp/oauth/callback", true),
            ("https://connector.example/other", false),
        ],
    )
    .await;
}

#[tokio::test]
async fn an_exclusive_loopback_entry_allows_any_port_and_path_on_that_host() {
    assert_callbacks(
        true,
        &["http://127.0.0.1", "http://localhost/"],
        &[
            ("http://127.0.0.1:52817/callback", true),
            ("http://localhost:8080/mcp/oauth/callback", true),
            ("http://[::1]:3000/callback", false),
            ("https://claude.ai/api/mcp/auth_callback", false),
        ],
    )
    .await;
}

#[tokio::test]
async fn an_empty_exclusive_list_allows_no_callback() {
    assert_callbacks(
        true,
        &[],
        &[
            ("http://127.0.0.1:52817/callback", false),
            ("https://claude.ai/api/mcp/auth_callback", false),
        ],
    )
    .await;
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
        TestTenant, attach_managed_policy, basic_authorization, create_member, issue_tenant_key,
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
        let tenant = TestTenant::new(&request, &ctx).await;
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
        let key_id: uuid::Uuid = crate::requests::fixtures::uuid(&key["access_key_id"]);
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
            // A disabled key renews nothing, but the session it already issued keeps working.
            request.patch(&format!("/api/access-keys/{key_id}"))
                .add_header("Authorization", format!("Bearer {issuer}"))
                .json(&json!({"enabled":false})).await.assert_status_ok();
            refresh(next.json::<Value>()["refresh_token"].as_str().unwrap()).await
                .assert_status(StatusCode::UNAUTHORIZED);
            assert!(Keys::find_by_id(session).one(db).await.unwrap().is_some());
            request.patch(&format!("/api/access-keys/{key_id}"))
                .add_header("Authorization", format!("Bearer {issuer}"))
                .json(&json!({"enabled":true})).await.assert_status_ok();
            // Deleting the key removes its refresh tokens and leaves the session to expire.
            request.delete(&format!("/api/access-keys/{key_id}"))
                .add_header("Authorization", format!("Bearer {issuer}"))
                .await.assert_status(StatusCode::NO_CONTENT);
            // Deleted rather than revoked, and the session is still usable.
            assert_eq!(Keys::find().filter(Column::Kind.eq("mcp_refresh"))
                .filter(Column::OauthKeyId.eq(key_id)).all(db).await.unwrap().len(), 0);
            let kept = Keys::find_by_id(session).one(db).await.unwrap().unwrap();
            assert!(kept.revoked_at.is_none() && kept.enabled);
        }
        refresh(next.json::<Value>()["refresh_token"].as_str().unwrap()).await.assert_status(StatusCode::UNAUTHORIZED);
        page(redirect).await.assert_status(StatusCode::UNAUTHORIZED);
    }).await;
}

#[tokio::test]
async fn the_tenant_root_approves_an_oauth_client_and_refreshes_its_session() {
    use aws_lc_rs::digest::{SHA256, digest};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    let overrides = [(
        "settings.mcp.oauth",
        json!({"origin":"https://yorishiro.example"}),
    )];
    boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        let redirect = "http://127.0.0.1:8765/callback";
        let root =
            json!({"email":"approving-root@example.com","password":"approving-root-password"});
        request
            .post("/auth/signup")
            .json(&root)
            .await
            .assert_status(StatusCode::CREATED);
        let login = request
            .post("/auth/web/root/login")
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&root)
            .await;
        login.assert_status_ok();
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let registered = request
            .post("/auth/rest/register")
            .json(&json!({
                "redirect_uris":[redirect], "token_endpoint_auth_method":"none"
            }))
            .await;
        registered.assert_status(StatusCode::CREATED);
        let client = registered.json::<Value>()["client_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let verifier = URL_SAFE_NO_PAD.encode([43; 32]);
        let approved = request
            .post("/auth/rest/approve")
            .add_header("Cookie", cookie)
            .add_header("Sec-Fetch-Site", "same-origin")
            .json(&json!({
                "client_id":client, "redirect_uri":redirect,
                "code_challenge":URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes())),
                "user_id":login.json::<Value>()["user_id"],
            }))
            .await;
        approved.assert_status_ok();
        let url =
            reqwest::Url::parse(approved.json::<Value>()["redirect"].as_str().unwrap()).unwrap();
        let code = url
            .query_pairs()
            .find(|(name, _)| name == "code")
            .unwrap()
            .1
            .into_owned();
        let tokens = request
            .post("/auth/rest/token")
            .form(&json!({
                "grant_type":"authorization_code", "code":code, "code_verifier":verifier,
                "redirect_uri":redirect, "client_id":client,
            }))
            .await;
        tokens.assert_status_ok();
        let refreshed = request
            .post("/auth/rest/token")
            .form(&json!({
                "grant_type":"refresh_token", "client_id":client,
                "refresh_token":tokens.json::<Value>()["refresh_token"],
            }))
            .await;
        refreshed.assert_status_ok();
        let identity = request
            .get("/api/caller-identity")
            .add_header(
                "Authorization",
                format!(
                    "Bearer {}",
                    refreshed.json::<Value>()["access_token"].as_str().unwrap()
                ),
            )
            .await
            .json::<Value>();
        assert_eq!(identity["tenant_root"], true);
    })
    .await;
}
