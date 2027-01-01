use crate::requests::fixtures::{self, TenantArgs, TestTenant};
use crate::requests::{boot_request, boot_request_with_timezone};
use axum::http::StatusCode;
use chrono::{Offset, TimeZone};
use sea_orm::{EntityTrait, QueryOrder};
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::access_keys::WORKSPACE_HEADER;
mod issuance_race;
mod mcp;

#[tokio::test]
async fn root_cannot_create_access_keys_and_a_session_is_not_an_access_key() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let delegated = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator).await;
        let (target, _) = yorishiro::models::tenancy::issue_login_key(
            &ctx.db,
            tenant.owner_id,
            None,
            Some(tenant.tenant_id),
        )
        .await
        .unwrap();
        let root = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let path = format!("/api/access-keys/{}", target.id);

        let denied = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {root}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"root-integration"}}))
            .await;
        denied.assert_status(StatusCode::FORBIDDEN);
        assert!(denied.text().contains("create an IAM user"));

        request
            .patch(&path)
            .add_header("Authorization", format!("Bearer {delegated}"))
            .json(&serde_json::json!({"enabled":false}))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        request
            .delete(&path)
            .add_header("Authorization", format!("Bearer {delegated}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        // A session ends by expiry or by ending what issued it; even the root session is not an IAM access key.
        request
            .delete(&path)
            .add_header("Authorization", format!("Bearer {root}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
async fn a_second_key_inherits_the_issuer_expiry_and_the_limit_is_two() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let tenant_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator).await;
        let owner = format!("Bearer {tenant_key}");
        let issued = request
            .post("/api/access-keys")
            .add_header("Authorization", &owner)
            .json(&serde_json::json!({"resource_tags":{"Name":"short-admin"}}))
            .await;
        issued.assert_status(StatusCode::CREATED);
        let issued = issued.json::<Value>();
        let auth = fixtures::basic_authorization(&issued);
        let inherited = request
            .post("/api/access-keys")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"inherit"}}))
            .await;
        inherited.assert_status(StatusCode::CREATED);
        assert_eq!(
            inherited.json::<Value>()["expires_at"],
            issued["expires_at"]
        );
        request
            .post("/api/access-keys")
            .add_header("Authorization", &auth)
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .json(&serde_json::json!({"resource_tags":{"Name":"third-key"}}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one credential history compares authorized and denied updates and deletion while tracking one-time plaintext disclosure"
)]
async fn access_key_lifecycle_is_admin_only_and_secret_is_one_time() {
    boot_request_with_timezone::<App, _, _>("Asia/Tokyo", |request, ctx| async move {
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
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let owner_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator).await;

        assert_eq!(
            request.get("/api/access-keys").await.status_code(),
            StatusCode::UNAUTHORIZED
        );

        let created = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .json(&serde_json::json!({ "resource_tags":{"Name":"my-client"} }))
            .await;
        assert_eq!(created.status_code(), StatusCode::CREATED);
        let created_body: Value = created.json();
        assert_eq!(
            created_body["resource_tags"],
            serde_json::json!({"Name":"my-client"})
        );
        assert_eq!(created_body["identity_kind"], "user");
        let secret = created_body["credentials"]["YORISHIRO_SECRET_ACCESS_KEY"]
            .as_str()
            .unwrap();
        let key_id = created_body["credentials"]["YORISHIRO_ACCESS_KEY_ID"]
            .as_str()
            .unwrap();
        assert_eq!(key_id, created_body["prefix"]);
        assert_eq!(key_id.len(), 20);
        assert!(key_id.starts_with("YKIA"));
        assert!(
            key_id
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        );
        assert_eq!(secret.len(), 40);
        assert!(created_body["access_key_id"].as_str().is_some());
        assert!(created_body["created_at"].as_str().is_some());
        let created_at =
            chrono::DateTime::parse_from_rfc3339(created_body["created_at"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            created_at.offset().local_minus_utc(),
            timezone
                .offset_from_utc_datetime(&created_at.naive_utc())
                .fix()
                .local_minus_utc()
        );

        let full_key = fixtures::basic_authorization(&created_body);
        let identity = request
            .get("/api/caller-identity")
            .add_header("Authorization", &full_key)
            .await;
        assert_eq!(identity.status_code(), StatusCode::OK);
        let identity = identity.json::<Value>();
        assert_eq!(identity["identity_kind"], created_body["identity_kind"]);
        let unsupported = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .json(&serde_json::json!({"resource_tags":{"Name":"unsupported"}, "binding":"tenant"}))
            .await;
        assert_eq!(unsupported.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let listed = request
            .get("/api/access-keys")
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .await;
        assert_eq!(listed.status_code(), StatusCode::OK);
        let listed_body: Value = listed.json();
        assert!(listed_body.to_string().contains("my-client"));
        assert!(!listed_body.to_string().contains(secret));
        assert!(!listed_body.to_string().contains("key_hash"));
        let record = listed_body["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["access_key_id"] == created_body["access_key_id"])
            .unwrap();
        assert_eq!(record["identity_kind"], created_body["identity_kind"]);
        assert_eq!(record["workspace_id"], created_body["workspace_id"]);
        assert_eq!(record["tenant_id"], created_body["tenant_id"]);
        assert_eq!(record["user_id"], created_body["user_id"]);
        for created_at in listed_body["keys"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|key| key["created_at"].as_str())
        {
            let created_at = chrono::DateTime::parse_from_rfc3339(created_at).unwrap();
            assert_eq!(
                created_at.offset().local_minus_utc(),
                timezone
                    .offset_from_utc_datetime(&created_at.naive_utc())
                    .fix()
                    .local_minus_utc()
            );
        }

        let authenticated = request
            .get("/api/caller-identity")
            .add_header("Authorization", &full_key)
            .await;
        assert_eq!(authenticated.status_code(), StatusCode::OK);

        let access_key_id: Uuid = fixtures::uuid(&created_body["access_key_id"]);
        let revoked = request
            .delete(&format!("/api/access-keys/{access_key_id}"))
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .await;
        assert_eq!(revoked.status_code(), StatusCode::NO_CONTENT);
        let row = yorishiro::models::access_keys::Entity::find_by_id(access_key_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.secret_ciphertext, None, "a deleted key keeps no secret");
        // A key revoked by an earlier release still holds its secret until the scheduled purge.
        let mut earlier: yorishiro::models::access_keys::ActiveModel = row.into();
        earlier.secret_ciphertext = sea_orm::ActiveValue::Set(Some(vec![1]));
        let earlier = sea_orm::ActiveModelTrait::update(earlier, &ctx.db)
            .await
            .unwrap();
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"purge_expired_sessions".to_owned()),
            &loco_rs::task::Vars::default(),
        )
        .await
        .unwrap();
        let purged = yorishiro::models::access_keys::Entity::find_by_id(earlier.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(purged.secret_ciphertext, None);
        // An expired key cannot be extended, so its secret goes as well.
        let mut expired: yorishiro::models::access_keys::ActiveModel = purged.into();
        expired.secret_ciphertext = sea_orm::ActiveValue::Set(Some(vec![1]));
        expired.revoked_at = sea_orm::ActiveValue::Set(None);
        expired.expires_at = sea_orm::ActiveValue::Set(Some(
            (chrono::Utc::now() - chrono::Duration::minutes(1)).fixed_offset(),
        ));
        let expired = sea_orm::ActiveModelTrait::update(expired, &ctx.db)
            .await
            .unwrap();
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"purge_expired_sessions".to_owned()),
            &loco_rs::task::Vars::default(),
        )
        .await
        .unwrap();
        let purged = yorishiro::models::access_keys::Entity::find_by_id(expired.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(purged.secret_ciphertext, None);
        // Back to revoked for the checks below.
        let mut restored: yorishiro::models::access_keys::ActiveModel = purged.into();
        restored.revoked_at = sea_orm::ActiveValue::Set(Some(chrono::Utc::now().fixed_offset()));
        sea_orm::ActiveModelTrait::update(restored, &ctx.db)
            .await
            .unwrap();

        let no_longer_authenticated = request
            .get("/api/caller-identity")
            .add_header("Authorization", &full_key)
            .await;
        assert_eq!(
            no_longer_authenticated.status_code(),
            StatusCode::UNAUTHORIZED
        );

        assert_eq!(
            request
                .delete(&format!("/api/access-keys/{access_key_id}"))
                .add_header("Authorization", format!("Bearer {owner_key}"))
                .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
                .await
                .status_code(),
            StatusCode::NOT_FOUND
        );

        let invalid = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .json(&serde_json::json!({ "resource_tags":{"yrn:owner":"x"} }))
            .await;
        assert_eq!(invalid.status_code(), StatusCode::UNPROCESSABLE_ENTITY);

        let missing = request
            .delete("/api/access-keys/not-a-uuid")
            .add_header("Authorization", format!("Bearer {owner_key}"))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .await;
        assert_eq!(missing.status_code(), StatusCode::BAD_REQUEST);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the same tenant compares issuer roles and credential bindings before using and listing the issued keys"
)]
async fn tenant_scoped_issuance_keeps_binding_and_admin_ceiling() {
    use sea_orm::TransactionTrait;
    use yorishiro::models::tenancy;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let administrator = fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = fixtures::try_issue_login(
            &ctx.db,
            tenant.tenant_id,
            Some(administrator))
        .await
        .expect("bootstrap tenant-scoped key");
        let created = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {}", issuer.plaintext))
            .json(&serde_json::json!({
                "resource_tags":{"Name":"tenant-scoped"},
            }))
            .await;
        created.assert_status(StatusCode::CREATED);
        let record = created.json::<Value>();
        assert!(record["workspace_id"].is_null(), "response: {record:?}");
        assert_eq!(record["tenant_id"], tenant.tenant_id.to_string());

        let member = fixtures::create_member(&request, &ctx, tenant.tenant_id, "tenant-scoped-member").await;
        let member_key = fixtures::issue_access_key(
            &ctx,
            tenant.workspace_id,
            member.id,
        )
        .await;
        request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {member_key}"))
            .json(&serde_json::json!({"resource_tags":{"Name":"member-tenant"}}))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        let member_tenant_key = fixtures::try_issue_login(
            &ctx.db, tenant.tenant_id,
            Some(member.id)).await.unwrap();
        let _elevated = fixtures::try_issue_login(
            &ctx.db, tenant.tenant_id,
            Some(member.id)).await.unwrap();
        let document = serde_json::json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"iam:CreateAccessKey",
            "Resource":format!("yrn:tenant:{}", tenant.tenant_id)}]});
        let policy = request.post("/api/policies")
            .add_header("Authorization", format!("Bearer {}", issuer.plaintext))
            .json(&serde_json::json!({"name":"member-issuance","document":document})).await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<Value>()["policy_id"].as_str().unwrap().to_owned();
        let attachment = format!("/api/users/{}/policies/{policy_id}", member.id);
        request.put(&attachment).add_header("Authorization", format!("Bearer {}", issuer.plaintext))
            .await.assert_status(StatusCode::NO_CONTENT);
        request.post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {}", member_tenant_key.plaintext))
            .json(&serde_json::json!({"resource_tags":{"Name":"iam-member-write"}}))
            .await.assert_status(StatusCode::CREATED);
        request.delete(&attachment).add_header("Authorization", format!("Bearer {}", issuer.plaintext))
            .await.assert_status(StatusCode::NO_CONTENT);
        request.post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {}", member_tenant_key.plaintext))
            .json(&serde_json::json!({"resource_tags":{"Name":"denied-member"}}))
            .await.assert_status(StatusCode::FORBIDDEN);

        let inaccessible = fixtures::create_workspace(&ctx, tenant.tenant_id, "no-policy").await;
        let ungranted = fixtures::create_key(
            &ctx.db, inaccessible.id, Some(member.id),
        ).await.expect("workspace-bound issuance succeeds");
        request.get("/api/entities")
            .add_header("Authorization", format!("Bearer {}", ungranted.plaintext))
            .add_header(WORKSPACE_HEADER, inaccessible.id.to_string())
            .await.assert_status(StatusCode::NOT_FOUND);
        request.get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {}", member_tenant_key.plaintext))
            .add_header(WORKSPACE_HEADER, inaccessible.id.to_string())
            .await.assert_status(StatusCode::OK);
        let denied = request.get(&format!("/api/workspaces/{}", inaccessible.id))
            .add_header("Authorization", format!("Bearer {}", member_tenant_key.plaintext))
            .await;
        denied.assert_status(StatusCode::NOT_FOUND);
        let missing = request.get(&format!("/api/workspaces/{}", Uuid::now_v7()))
            .add_header("Authorization", format!("Bearer {}", member_tenant_key.plaintext))
            .await;
        missing.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(denied.json::<Value>(), missing.json::<Value>());

        let full_key = fixtures::basic_authorization(&record);
        let txn = ctx.db.begin().await.unwrap();
        let second_name = format!("second-key-target-{}", Uuid::now_v7());
        let second = tenancy::create_workspace(&txn, tenant.tenant_id, &second_name, None).await.unwrap();
        txn.commit().await.unwrap();
        request.get("/api/caller-identity")
            .add_header("Authorization", &full_key)
            .add_header(WORKSPACE_HEADER, second.id.to_string())
            .await.assert_status(StatusCode::OK);
        request
            .get("/api/workspaces")
            .add_header("Authorization", &full_key)
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .await
            .assert_status(StatusCode::OK);
        let listed = request
            .get("/api/access-keys")
            .add_header("Authorization", format!("Bearer {}", issuer.plaintext))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .await;
        listed.assert_status(StatusCode::OK);
        let keys = listed.json::<Value>();
        assert!(
            keys["keys"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key["access_key_id"] == record["access_key_id"])
        );
        request
            .delete(&format!("/api/access-keys/{}", record["access_key_id"].as_str().unwrap()))
            .add_header("Authorization", format!("Bearer {}", issuer.plaintext))
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request.get("/api/caller-identity")
            .add_header("Authorization", &full_key)
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .await.assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn update_changes_name_and_enabled_flag() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let tenant_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator).await;
        let auth = format!("Bearer {tenant_key}");
        let created = request
            .post("/api/access-keys")
            .add_header("Authorization", &auth)
            .add_header(WORKSPACE_HEADER, tenant.workspace_id.to_string())
            .json(&serde_json::json!({"resource_tags":{"Name":"before"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created: Value = created.json();
        let path = format!(
            "/api/access-keys/{}",
            created["access_key_id"].as_str().unwrap()
        );
        let secret = fixtures::basic_authorization(&created);

        let updated = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"after","team":"ops"}}))
            .await;
        updated.assert_status(StatusCode::OK);
        let updated: Value = updated.json();
        assert_eq!(
            updated["resource_tags"],
            serde_json::json!({"Name":"after","team":"ops"})
        );
        assert_eq!(updated["expires_at"], created["expires_at"]);
        assert_eq!(updated["enabled"], true);
        assert_eq!(updated["state"], "active");

        let disabled = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"enabled":false}))
            .await;
        disabled.assert_status(StatusCode::OK);
        assert_eq!(disabled.json::<Value>()["state"], "disabled");
        request
            .get("/api/caller-identity")
            .add_header("Authorization", &secret)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);

        let enabled = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"enabled":true}))
            .await;
        enabled.assert_status(StatusCode::OK);
        let enabled: Value = enabled.json();
        assert_eq!(enabled["expires_at"], created["expires_at"]);
        request
            .get("/api/caller-identity")
            .add_header("Authorization", &secret)
            .await
            .assert_status(StatusCode::OK);

        request
            .patch(&format!("/api/access-keys/{}", Uuid::new_v4()))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"missing"}}))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        request
            .delete(&path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let actions: Vec<String> = yorishiro::models::api_events::Entity::find()
            .order_by_asc(yorishiro::models::_entities::api_events::Column::CreatedAt)
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.phase == "completed")
            .flat_map(|event| event.resources.as_array().cloned().unwrap_or_default())
            .filter(|resource| resource["detail"]["access_key_id"] == created["access_key_id"])
            .filter_map(|resource| resource["action"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            actions,
            [
                "iam:CreateAccessKey",
                "iam:UpdateAccessKey",
                "iam:UpdateAccessKey",
                "iam:UpdateAccessKey",
                "iam:DeleteAccessKey"
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn update_rejects_invalid_key_metadata() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let auth = format!(
            "Bearer {}",
            fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator).await
        );
        let created = request
            .post("/api/access-keys")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"validation"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created: Value = created.json();
        let path = format!(
            "/api/access-keys/{}",
            created["access_key_id"].as_str().unwrap()
        );
        for body in [
            serde_json::json!({"resource_tags":{"yrn:owner":"x"}}),
            serde_json::json!({"unknown":1}),
        ] {
            request
                .patch(&path)
                .add_header("Authorization", &auth)
                .json(&body)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
    })
    .await;
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    use aws_lc_rs::hmac::{HMAC_SHA256, Key, sign};
    sign(&Key::new(HMAC_SHA256, key), data.as_bytes())
        .as_ref()
        .to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    use aws_lc_rs::digest::{SHA256, digest};
    hex(digest(&SHA256, data).as_ref())
}

fn empty_payload_hash() -> String {
    sha256_hex(b"")
}

/// Signs a GET with `AWS4-HMAC-SHA256` the way an AWS SDK does.
///
/// Returns the Authorization header and the `x-amz-date` to send.
fn sign(
    access_key_id: &str,
    secret: &str,
    host: &str,
    path: &str,
    token: Option<&str>,
) -> (String, String) {
    use std::fmt::Write;
    let now = chrono::Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let payload_hash = empty_payload_hash();
    let mut signed_headers = "host;x-amz-content-sha256;x-amz-date".to_owned();
    let mut canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    if let Some(token) = token {
        signed_headers.push_str(";x-amz-security-token");
        let _ = writeln!(canonical_headers, "x-amz-security-token:{token}");
    }
    let canonical_request =
        format!("GET\n{path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date}/us-east-1/yorishiro/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let mut key = format!("AWS4{secret}").into_bytes();
    for part in scope.split('/').take(3) {
        key = hmac(&key, part);
    }
    key = hmac(&key, "aws4_request");
    let signature = hex(&hmac(&key, &string_to_sign));
    (
        format!(
            "AWS4-HMAC-SHA256 Credential={access_key_id}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
        ),
        amz_date,
    )
}

#[tokio::test]
async fn a_sigv4_signed_request_authenticates_with_the_issued_secret() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let owner_key = fixtures::issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await;
        let created = request
            .post("/api/access-keys")
            .add_header("Authorization", format!("Bearer {}", owner_key.plaintext))
            .json(&serde_json::json!({"resource_tags":{"Name":"signing-client"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created: Value = created.json();
        let access_key_id = created["credentials"]["YORISHIRO_ACCESS_KEY_ID"]
            .as_str()
            .unwrap();
        let secret = created["credentials"]["YORISHIRO_SECRET_ACCESS_KEY"]
            .as_str()
            .unwrap();

        // The test client sends the server it is bound to as Host.
        let address = request
            .server_address()
            .expect("the test server has an address");
        let host = format!(
            "{}:{}",
            address.host_str().unwrap(),
            address.port().unwrap()
        );
        let (authorization, amz_date) =
            sign(access_key_id, secret, &host, "/api/caller-identity", None);
        let payload_hash = empty_payload_hash();

        let identity = request
            .get("/api/caller-identity")
            .add_header("Authorization", authorization.clone())
            .add_header("x-amz-date", amz_date.clone())
            .add_header("x-amz-content-sha256", payload_hash.clone())
            .await;
        identity.assert_status(StatusCode::OK);
        assert_eq!(
            identity.json::<Value>()["tenant_id"],
            tenant.tenant_id.to_string()
        );

        let (head, _) = authorization.rsplit_once("Signature=").unwrap();
        request
            .get("/api/caller-identity")
            .add_header(
                "Authorization",
                format!("{head}Signature={}", "0".repeat(64)),
            )
            .add_header("x-amz-date", amz_date)
            .add_header("x-amz-content-sha256", payload_hash)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

/// A session is three parts, and a signed request must present its token.
#[tokio::test]
async fn a_signed_session_request_requires_its_token() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let session = fixtures::issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await;
        let (access_key_id, secret, token) = session.parts().unwrap();
        let address = request
            .server_address()
            .expect("the test server has an address");
        let host = format!(
            "{}:{}",
            address.host_str().unwrap(),
            address.port().unwrap()
        );
        let payload_hash = empty_payload_hash();

        let (authorization, amz_date) = sign(
            access_key_id,
            secret,
            &host,
            "/api/caller-identity",
            Some(token),
        );
        request
            .get("/api/caller-identity")
            .add_header("Authorization", authorization)
            .add_header("x-amz-date", amz_date)
            .add_header("x-amz-content-sha256", payload_hash.clone())
            .add_header("x-amz-security-token", token.to_owned())
            .await
            .assert_status(StatusCode::OK);

        // The same secret without its token is not enough.
        let (authorization, amz_date) =
            sign(access_key_id, secret, &host, "/api/caller-identity", None);
        request
            .get("/api/caller-identity")
            .add_header("Authorization", authorization)
            .add_header("x-amz-date", amz_date)
            .add_header("x-amz-content-sha256", payload_hash.clone())
            .await
            .assert_status(StatusCode::UNAUTHORIZED);

        // A token the key was not issued with is rejected after the signature verifies.
        let (authorization, amz_date) = sign(
            access_key_id,
            secret,
            &host,
            "/api/caller-identity",
            Some("wrong-token"),
        );
        request
            .get("/api/caller-identity")
            .add_header("Authorization", authorization)
            .add_header("x-amz-date", amz_date)
            .add_header("x-amz-content-sha256", payload_hash)
            .add_header("x-amz-security-token", "wrong-token")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}
