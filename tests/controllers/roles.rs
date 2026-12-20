use axum::http::StatusCode;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder,
};
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::_entities::{access_keys as access_key_rows, api_events};
use yorishiro::models::access_keys;

use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
use crate::requests::fixtures::{TenantArgs, TestTenant};

const ISSUER: &str = "https://workloads.example.org";
const AUDIENCE: &str = "yorishiro-test";
const SUBJECT: &str = "project:example:main";

fn identity_provider() -> (EncodingKey, String) {
    let dir = tempfile::tempdir().unwrap();
    let private_key = dir.path().join("workload.pem");
    let generated = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-out"])
        .arg(&private_key)
        .output()
        .unwrap();
    assert!(generated.status.success());
    let public = std::process::Command::new("openssl")
        .args(["pkey", "-pubout", "-in"])
        .arg(&private_key)
        .output()
        .unwrap();
    assert!(public.status.success());
    let key = EncodingKey::from_rsa_pem(&std::fs::read(private_key).unwrap()).unwrap();
    (key, String::from_utf8(public.stdout).unwrap())
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies one workload lifecycle through both public transports"
)]
async fn workload_oidc_renews_without_long_term_keys_and_revokes_live_sessions() {
    let (signing_key, public_key) = identity_provider();
    // Several deliberate exchanges run within one rate window.
    let overrides = [(
        "settings.rate_limit.auth_max_requests",
        serde_json::json!(30),
    )];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root = format!("Bearer {}", tenant.api_key);
        let sibling = request
            .post("/api/workspaces")
            .add_header("Authorization", &root)
            .json(&json!({"resource_tags":{"Name":"excluded"}}))
            .await;
        sibling.assert_status(StatusCode::CREATED);
        let sibling_id = sibling.json::<Value>()["workspace_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let role_request = json!({
            "assume_role_policy": trust_policy(),
            "public_key_pem": public_key,
            "policy": {"Version":"2012-10-17","Statement":[
                {"Effect":"Allow","Action":"workspace:GetWorkspace",
                 "Resource":format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id)},
                {"Effect":"Allow","Action":"iam:CreateAccessKey",
                 "Resource":format!("yrn:tenant:{}", tenant.tenant_id)}
            ]}
        });
        let role = request
            .post("/api/roles")
            .add_header("Authorization", &root)
            .json(&role_request)
            .await;
        role.assert_status(StatusCode::CREATED);
        let role_id = role.json::<Value>()["role_id"].as_str().unwrap().to_owned();
        assert_eq!(
            access_keys::Entity::find()
                .filter(
                    yorishiro::models::_entities::access_keys::Column::TenantId
                        .eq(tenant.tenant_id)
                )
                .filter(yorishiro::models::_entities::access_keys::Column::Kind.eq("long_term"))
                .count(&ctx.db)
                .await
                .unwrap(),
            0
        );
        let now = chrono::Utc::now().timestamp();
        let assertion = |issuer: &str, audience: &str, subject: &str, expires: i64| {
            encode(
                &Header::new(Algorithm::RS256),
                &json!({
                    "iss":issuer, "aud":audience, "sub":subject, "exp":expires
                }),
                &signing_key,
            )
            .unwrap()
        };
        let exchange = |assertion: &str| {
            request
                .post("/auth/workload/token")
                .json(&json!({"role_id":role_id,"assertion":assertion}))
        };
        for rejected in [
            assertion("https://other.example.org", AUDIENCE, SUBJECT, now + 300),
            assertion(ISSUER, "another-audience", SUBJECT, now + 300),
            assertion(ISSUER, AUDIENCE, "other-subject", now + 300),
            assertion(ISSUER, AUDIENCE, SUBJECT, now - 1),
            // A captured assertion must not stay replayable for long.
            assertion(ISSUER, AUDIENCE, SUBJECT, now + 7200),
            // An assertion is unusable before its nbf.
            encode(
                &Header::new(Algorithm::RS256),
                &json!({"iss":ISSUER, "aud":AUDIENCE, "sub":SUBJECT, "exp":now + 300, "nbf":now + 60}),
                &signing_key,
            )
            .unwrap(),
            "not-a-signed-assertion".into(),
        ] {
            exchange(&rejected)
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
        }
        // RFC 7519 allows the single audience to be the one-element array form.
        let array_audience = encode(
            &Header::new(Algorithm::RS256),
            &json!({"iss":ISSUER, "aud":[AUDIENCE], "sub":SUBJECT, "exp":now + 300}),
            &signing_key,
        )
        .unwrap();
        exchange(&array_audience).await.assert_status_ok();
        // A role may set how long its sessions last.
        let mut timed_request = role_request.clone();
        timed_request["session_seconds"] = json!(899);
        request.post("/api/roles").add_header("Authorization", &root).json(&timed_request)
            .await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        timed_request["session_seconds"] = json!(43_201);
        request.post("/api/roles").add_header("Authorization", &root).json(&timed_request)
            .await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        timed_request["session_seconds"] = json!(3_600);
        let timed = request.post("/api/roles").add_header("Authorization", &root).json(&timed_request).await;
        timed.assert_status(StatusCode::CREATED);
        let timed = timed.json::<Value>();
        assert_eq!(timed["session_seconds"], 3_600);
        let timed_session = request.post("/auth/workload/token")
            .json(&json!({"role_id":timed["role_id"],"assertion":assertion(ISSUER, AUDIENCE, SUBJECT, now + 300)})).await;
        timed_session.assert_status_ok();
        assert_eq!(timed_session.json::<Value>()["expires_in"], 3_600);
        let first = exchange(&assertion(ISSUER, AUDIENCE, SUBJECT, now + 300)).await;
        first.assert_status_ok();
        assert_eq!(first.headers()["cache-control"], "no-store");
        let first = first.json::<Value>();
        let first_key = first["access_token"].as_str().unwrap();
        assert!(first_key.starts_with("YSIA"));
        assert_eq!(
            first_key,
            format!(
                "{}_{}_{}",
                first["access_key_id"].as_str().unwrap(),
                first["secret_access_key"].as_str().unwrap(),
                first["session_token"].as_str().unwrap(),
            ),
        );
        assert_eq!(first["expires_in"], 3_600);
        let identity = |key: &str| {
            request
                .get("/api/caller-identity")
                .add_header("Authorization", format!("Bearer {key}"))
        };
        let current = identity(first_key).await;
        current.assert_status_ok();
        assert_eq!(current.json::<Value>()["role_id"], role_id);
        // The exchange event belongs to the role's tenant and names the key it issued, so the
        // trail still links a session to its issuer after the key expires and is purged.
        let issued = access_key_rows::Entity::find()
            .filter(access_key_rows::Column::RoleId.eq(Uuid::parse_str(&role_id).unwrap()))
            .order_by_desc(access_key_rows::Column::CreatedAt)
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("issued session");
        let exchange_event = api_events::Entity::find()
            .filter(api_events::Column::EventName.eq("POST /auth/workload/token"))
            .filter(api_events::Column::TenantId.eq(tenant.tenant_id))
            .order_by_desc(api_events::Column::CreatedAt)
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("exchange is attributed to the role's tenant");
        let resources = exchange_event.resources.to_string();
        assert!(resources.contains(&issued.id.to_string()), "{resources}");
        assert!(resources.contains(&*role_id), "{resources}");
        assert!(resources.contains("workload_oidc"), "{resources}");

        let workspace = |id: &str, key: &str| {
            request
                .get(&format!("/api/workspaces/{id}"))
                .add_header("Authorization", format!("Bearer {key}"))
        };
        let allowed_id = tenant.workspace_id.to_string();
        workspace(&allowed_id, first_key).await.assert_status_ok();
        let denied = workspace(&sibling_id, first_key).await;
        assert!(matches!(
            denied.status_code(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ));
        request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {first_key}"))
            .json(&json!({}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        let mcp = initialize(&request).await;
        let allowed = call_tool(
            &request,
            &mcp,
            first_key,
            "get_workspace",
            json!({"workspace_id":allowed_id}),
        )
        .await;
        assert_eq!(tool_result_json(&allowed)["workspace_id"], allowed_id);
        let rejected = call_tool(
            &request,
            &mcp,
            first_key,
            "get_workspace",
            json!({"workspace_id":sibling_id}),
        )
        .await;
        assert_eq!(rejected["result"]["isError"], true);

        let session_id = Uuid::parse_str(first["session_id"].as_str().unwrap()).unwrap();
        let row = access_keys::Entity::find_by_id(session_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.role_id,
            Some(Uuid::parse_str(&role_id).unwrap())
        );
        let mut row: access_keys::ActiveModel = row.into();
        row.expires_at = Set(Some(
            (chrono::Utc::now() - chrono::Duration::seconds(1)).fixed_offset(),
        ));
        row.update(&ctx.db).await.unwrap();
        identity(first_key)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let expired = call_tool(&request, &mcp, first_key, "get_caller_identity", json!({})).await;
        assert_eq!(expired["error"]["message"], "authentication failed");

        let fresh = assertion(ISSUER, AUDIENCE, SUBJECT, now + 600);
        let renewed = exchange(&fresh).await;
        renewed.assert_status_ok();
        let renewed = renewed.json::<Value>();
        let new_key = renewed["access_token"].as_str().unwrap();
        assert_ne!(new_key, first_key);
        workspace(&allowed_id, new_key).await.assert_status_ok();
        let renewed = call_tool(
            &request, &mcp, new_key, "get_workspace", json!({"workspace_id":allowed_id}),
        ).await;
        assert_eq!(tool_result_json(&renewed)["workspace_id"], allowed_id);
        request
            .delete(&format!("/api/roles/{role_id}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        identity(new_key)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let revoked = call_tool(&request, &mcp, new_key, "get_caller_identity", json!({})).await;
        assert_eq!(revoked["error"]["message"], "authentication failed");
        exchange(&fresh)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn attached_role_policies_grant_and_stay_tenant_scoped() {
    let (signing_key, public_key) = identity_provider();
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root = format!("Bearer {}", tenant.api_key);
        let role = request
            .post("/api/roles")
            .add_header("Authorization", &root)
            .json(&json!({
                "assume_role_policy": trust_policy(),
                "public_key_pem": public_key,
                "policy": {"Version":"2012-10-17","Statement":[
                    {"Effect":"Allow","Action":"entity:GetEntity",
                     "Resource":format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id)}
                ]}
            }))
            .await;
        role.assert_status(StatusCode::CREATED);
        let role_id = role.json::<Value>()["role_id"].as_str().unwrap().to_owned();
        let assertion = encode(
            &Header::new(Algorithm::RS256),
            &json!({"iss":ISSUER,"aud":AUDIENCE,"sub":SUBJECT,"exp":chrono::Utc::now().timestamp()+300}),
            &signing_key,
        )
        .unwrap();
        let session = request
            .post("/auth/workload/token")
            .json(&json!({"role_id": role_id, "assertion": assertion}))
            .await;
        session.assert_status_ok();
        let session = format!(
            "Bearer {}",
            session.json::<Value>()["access_token"].as_str().unwrap()
        );
        // The role's own policy does not grant reading its workspace yet.
        request
            .get(&format!("/api/workspaces/{}", tenant.workspace_id))
            .add_header("Authorization", &session)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        // A policy attached to the role is evaluated with it.
        let policy = request
            .post("/api/policies")
            .add_header("Authorization", &root)
            .json(&json!({
                "name": "role-extra",
                "document": {"Version":"2012-10-17","Statement":[
                    {"Effect":"Allow","Action":"workspace:GetWorkspace",
                     "Resource":format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id)}
                ]}
            }))
            .await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<Value>()["policy_id"].as_str().unwrap().to_owned();
        request
            .put(&format!("/api/roles/{role_id}/policies/{policy_id}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let listed = request
            .get(&format!("/api/roles/{role_id}/policies"))
            .add_header("Authorization", &root)
            .await;
        listed.assert_status_ok();
        assert_eq!(listed.json::<Value>()[0]["policy_id"], policy_id);
        request
            .get(&format!("/api/workspaces/{}", tenant.workspace_id))
            .add_header("Authorization", &session)
            .await
            .assert_status_ok();
        request
            .delete(&format!("/api/roles/{role_id}/policies/{policy_id}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("/api/workspaces/{}", tenant.workspace_id))
            .add_header("Authorization", &session)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

fn trust_policy() -> Value {
    let host = ISSUER.trim_start_matches("https://");
    let conditions: std::collections::BTreeMap<String, Value> = [
        (format!("{host}:aud"), json!(AUDIENCE)),
        (format!("{host}:sub"), json!(SUBJECT)),
    ]
    .into_iter()
    .collect();
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": {"Federated": ISSUER},
            "Action": "sts:AssumeRoleWithWebIdentity",
            "Condition": {"StringEquals": conditions}
        }]
    })
}

#[tokio::test]
async fn role_trust_policy_is_validated_and_a_deny_wins() {
    let (signing_key, public_key) = identity_provider();
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root = format!("Bearer {}", tenant.api_key);
        let create = |trust: Value| {
            request
                .post("/api/roles")
                .add_header("Authorization", &root)
                .json(&json!({
                    "assume_role_policy": trust,
                    "public_key_pem": &public_key,
                    "policy": {"Version":"2012-10-17","Statement":[
                        {"Effect":"Allow","Action":"workspace:GetWorkspace",
                         "Resource":format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id)}
                    ]}
                }))
        };
        for rejected in [
            // Only a Federated principal is understood.
            json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"AWS":"*"},
                "Action":"sts:AssumeRoleWithWebIdentity","Condition":{"StringEquals":{
                "workloads.example.org:aud":AUDIENCE,"workloads.example.org:sub":SUBJECT}}}]}),
            // The subject condition is required.
            json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Federated":ISSUER},
                "Action":"sts:AssumeRoleWithWebIdentity","Condition":{"StringEquals":{
                "workloads.example.org:aud":AUDIENCE}}}]}),
            // Only StringEquals is understood.
            json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Federated":ISSUER},
                "Action":"sts:AssumeRoleWithWebIdentity","Condition":{"StringLike":{
                "workloads.example.org:aud":AUDIENCE,"workloads.example.org:sub":SUBJECT}}}]}),
        ] {
            create(rejected).await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
        // An explicit Deny for the same claims wins over the Allow.
        let denied = create(json!({"Version":"2012-10-17","Statement":[
            {"Effect":"Allow","Principal":{"Federated":ISSUER},"Action":"sts:AssumeRoleWithWebIdentity",
             "Condition":{"StringEquals":{"workloads.example.org:aud":AUDIENCE,"workloads.example.org:sub":SUBJECT}}},
            {"Effect":"Deny","Principal":{"Federated":ISSUER},"Action":"sts:AssumeRoleWithWebIdentity",
             "Condition":{"StringEquals":{"workloads.example.org:aud":AUDIENCE,"workloads.example.org:sub":SUBJECT}}}
        ]}))
        .await;
        denied.assert_status(StatusCode::CREATED);
        let role_id = denied.json::<Value>()["role_id"].as_str().unwrap().to_owned();
        let assertion = encode(
            &Header::new(Algorithm::RS256),
            &json!({"iss":ISSUER,"aud":AUDIENCE,"sub":SUBJECT,"exp":chrono::Utc::now().timestamp()+300}),
            &signing_key,
        )
        .unwrap();
        request
            .post("/auth/workload/token")
            .json(&json!({"role_id":role_id,"assertion":assertion}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}
