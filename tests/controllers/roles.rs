use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::fixtures::{TenantArgs, TestTenant};

const ISSUER: &str = "https://workloads.example.org";
const AUDIENCE: &str = "yorishiro-test";
const SUBJECT: &str = "project:example:main";

fn role_public_key() -> String {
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
    String::from_utf8(public.stdout).unwrap()
}

#[tokio::test]
async fn role_policy_attachments_can_be_managed() {
    let public_key = role_public_key();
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
        // A policy a role holds is not deleted out from under it.
        request
            .delete(&format!("/api/policies/{policy_id}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .delete(&format!("/api/roles/{role_id}/policies/{policy_id}"))
            .add_header("Authorization", &root)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let listed = request
            .get(&format!("/api/roles/{role_id}/policies"))
            .add_header("Authorization", &root)
            .await;
        listed.assert_status_ok();
        assert_eq!(listed.json::<Value>(), json!([]));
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
async fn role_trust_policy_is_validated_without_enabling_token_exchange() {
    let public_key = role_public_key();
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
            // A Deny statement would be stored and never applied.
            json!({"Version":"2012-10-17","Statement":[{"Effect":"Deny","Principal":{"Federated":ISSUER},
                "Action":"sts:AssumeRoleWithWebIdentity","Condition":{"StringEquals":{
                "workloads.example.org:aud":AUDIENCE,"workloads.example.org:sub":SUBJECT}}}]}),
        ] {
            create(rejected).await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let role = create(trust_policy()).await;
        role.assert_status(StatusCode::CREATED);
        request
            .post("/auth/workload/token")
            .json(&json!({"role_id":role.json::<Value>()["role_id"],"assertion":"unused"}))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}
