use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{self, TenantArgs, TestTenant};

fn allow(action: &str) -> Value {
    fixtures::policy_document("Allow", &[action], &["*".to_owned()])
}

#[tokio::test]
async fn named_workspace_policy_resources_bind_at_save_time() {
    boot_request::<App, _, _>(|request, ctx| async move {
        use crate::controllers::mcp::{initialize, mcp_call, tool_result_json};

        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let create_workspace = async || {
            let created = request
                .post("/api/workspaces")
                .add_header("Authorization", &auth)
                .json(&json!({"name":"Research","resource_tags":{"Name":"DisplayOnly"}}))
                .await;
            created.assert_status(StatusCode::CREATED);
            created.json::<Value>()
        };
        let original = create_workspace().await;
        let original_path = format!("/api/workspaces/{}", original["workspace_id"].as_str().unwrap());
        let document = |name: &str| json!({
            "Version":"2012-10-17",
            "Statement":{
                "Effect":"Allow",
                "Action":"workspace:GetWorkspace",
                "Resource":format!("yrn:workspace:{}:name/{name}", tenant.tenant_id)
            }
        });
        request.post("/api/policies").add_header("Authorization", &auth)
            .json(&json!({"name":"research-reader","document":document("DisplayOnly")}))
            .await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let created = request.post("/api/policies").add_header("Authorization", &auth)
            .json(&json!({"name":"research-reader","document":document("rESEARCH")}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let policy = created.json::<Value>();
        let policy_id = policy["policy_id"].as_str().unwrap();
        assert_eq!(policy["document"]["Statement"]["Resource"], original["yrn"]);

        let user = request.post("/api/users").add_header("Authorization", &auth)
            .json(&json!({"user_name":"researcher","password":"tenant-user-password"}))
            .await.json::<Value>();
        let user_id = user["user_id"].as_str().unwrap();
        request.put(&format!("/api/users/{user_id}/policies/{policy_id}"))
            .add_header("Authorization", &auth).await.assert_status(StatusCode::NO_CONTENT);
        let member_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, user_id.parse().unwrap()).await;
        let member = format!("Bearer {member_key}");
        request.get(&original_path).add_header("Authorization", &member).await.assert_status_ok();
        request.delete(&original_path).add_header("Authorization", &auth)
            .await.assert_status(StatusCode::NO_CONTENT);

        let replacement = create_workspace().await;
        assert_ne!(original["workspace_id"], replacement["workspace_id"]);
        let replacement_path = format!("/api/workspaces/{}", replacement["workspace_id"].as_str().unwrap());
        request.get(&replacement_path).add_header("Authorization", &member)
            .await.assert_status(StatusCode::NOT_FOUND);

        let session = initialize(&request).await;
        let result = mcp_call(&request, &session, &key, 2, "tools/call", json!({
            "name":"create_policy_version",
            "arguments":{
                "policy_id":policy_id,
                "document":fixtures::policy_document("Allow", &["workspace:GetWorkspace"], &[document("Research")["Statement"]["Resource"].as_str().unwrap().to_owned()]),
                "set_as_default":true
            }
        })).await;
        assert_eq!(tool_result_json(&result)["document"]["Statement"][0]["Resource"], json!([replacement["yrn"]]));
        request.get(&replacement_path).add_header("Authorization", &member).await.assert_status_ok();
    }).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one policy is versioned and evaluated through its whole life"
)]
async fn policies_are_named_and_versioned_and_evaluate_their_default_version() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let created = request
            .post("/api/policies")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"group-lister","document":allow("iam:ListGroups")}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let policy = created.json::<Value>();
        assert_eq!(
            policy["yrn"],
            format!("yrn:iam:{}:policy/group-lister", tenant.tenant_id)
        );
        assert_eq!(policy["managed"], false);
        let policy_id = policy["policy_id"].as_str().unwrap().to_owned();
        assert_eq!(policy_id.parse::<uuid::Uuid>().unwrap().get_version_num(), 4);
        let first_version = policy["default_version_id"].as_str().unwrap().to_owned();

        for (name, document, status) in [
            ("group-lister", allow("iam:ListGroups"), StatusCode::CONFLICT),
            ("GROUP-Lister", allow("iam:ListGroups"), StatusCode::CONFLICT),
            ("AdministratorAccess", allow("iam:ListGroups"), StatusCode::CONFLICT),
            ("administratoraccess", allow("iam:ListGroups"), StatusCode::CONFLICT),
            ("bad name", allow("iam:ListGroups"), StatusCode::UNPROCESSABLE_ENTITY),
            ("old-format", json!({"statements":[]}), StatusCode::UNPROCESSABLE_ENTITY),
            ("unknown-action", allow("iam:Nope"), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            request
                .post("/api/policies")
                .add_header("Authorization", &auth)
                .json(&json!({"name":name,"document":document}))
                .await
                .assert_status(status);
        }
        request
            .put(&format!("/api/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"name":"renamed","document":allow("iam:ListGroups")}))
            .await
            .assert_status(StatusCode::METHOD_NOT_ALLOWED);

        let user = request
            .post("/api/users")
            .add_header("Authorization", &auth)
            .json(&json!({"user_name":"dave","password":"tenant-user-password"}))
            .await
            .json::<Value>();
        let user_id = user["user_id"].as_str().unwrap().to_owned();
        request
            .put(&format!("/api/users/{user_id}/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let user_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, user_id.parse().unwrap()).await;
        let member = format!("Bearer {user_key}");
        let can_list_groups = || async {
            request
                .get("/api/groups")
                .add_header("Authorization", &member)
                .await
                .status_code()
        };
        assert_eq!(can_list_groups().await, StatusCode::OK);
        request
            .patch(&format!("/api/policies/{policy_id}"))
            .add_header("Authorization", &member)
            .json(&json!({"resource_tags":{"Name":"Unauthorized"}}))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        // A new version does not change evaluation until it becomes the default.
        let second = request
            .post(&format!("/api/policies/{policy_id}/versions"))
            .add_header("Authorization", &auth)
            .json(&json!({"document":fixtures::policy_document("Deny", &["iam:ListGroups"], &["*".to_owned()])}))
            .await;
        second.assert_status(StatusCode::CREATED);
        let second = second.json::<Value>();
        assert_eq!(second["version_number"], 2);
        assert_eq!(second["is_default"], false);
        let second_id = second["version_id"].as_str().unwrap().to_owned();
        assert_eq!(can_list_groups().await, StatusCode::OK);

        let switched = request
            .post(&format!("/api/policies/{policy_id}/versions/{second_id}:set-default"))
            .add_header("Authorization", &auth)
            .await;
        switched.assert_status_ok();
        assert_eq!(switched.json::<Value>()["is_default"], true);
        assert_eq!(can_list_groups().await, StatusCode::FORBIDDEN);
        let current = request
            .get(&format!("/api/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(current["default_version_id"], second_id);
        assert_eq!(current["document"]["Statement"][0]["Effect"], "Deny");

        let versions = request
            .get(&format!("/api/policies/{policy_id}/versions"))
            .add_header("Authorization", &auth)
            .await
            .json::<Vec<Value>>();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions.iter().filter(|v| v["is_default"] == true).count(), 1);
        let version = request
            .get(&format!("/api/policies/{policy_id}/versions/{first_version}"))
            .add_header("Authorization", &auth)
            .await;
        version.assert_status_ok();
        assert_eq!(version.json::<Value>()["version_number"], 1);

        request
            .delete(&format!("/api/policies/{policy_id}/versions/{second_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .post(&format!("/api/policies/{policy_id}/versions/{first_version}:set-default"))
            .add_header("Authorization", &auth)
            .await
            .assert_status_ok();
        assert_eq!(can_list_groups().await, StatusCode::OK);
        request
            .delete(&format!("/api/policies/{policy_id}/versions/{second_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);

        for _ in 0..4 {
            request
                .post(&format!("/api/policies/{policy_id}/versions"))
                .add_header("Authorization", &auth)
                .json(&json!({"document":allow("iam:ListUsers")}))
                .await
                .assert_status(StatusCode::CREATED);
        }
        request
            .post(&format!("/api/policies/{policy_id}/versions"))
            .add_header("Authorization", &auth)
            .json(&json!({"document":allow("iam:ListUsers")}))
            .await
            .assert_status(StatusCode::CONFLICT);

        let policy_path = format!("/api/policies/{policy_id}");
        request
            .delete(&policy_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        assert_eq!(can_list_groups().await, StatusCode::OK);
        request
            .delete(&format!("/api/users/{user_id}/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .delete(&policy_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("/api/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

/// Keep each document digest paired with its published version ID.
fn assert_managed_versions(listed: &[Value]) {
    for (policy, (name, version_id, digest)) in listed.iter().zip([
        (
            "AdministratorAccess",
            "6d170518-34d5-472d-9614-a12be1ce70cf",
            "113496d8f8dd96a266c613bbe29e56385781f6c9323dab4dc33b9b64e27750e8",
        ),
        (
            "PowerUserAccess",
            "319f2f39-9ac7-4acd-a8e7-eb3f027bc4a0",
            "ff8ffa232a2907ffb9632b719a3aa9f97c7de2ae56e75d0a1d34b3086027bd83",
        ),
        (
            "ReadOnlyAccess",
            "478c19b8-aecb-4c88-a745-4e5dd4004a0d",
            "e0a0cec979206615c936ac27e4082b6b4a33efa531622116069849bda5cb08e0",
        ),
        (
            "ViewOnlyAccess",
            "982c94fd-543b-45c8-909b-6834273ff407",
            "83a082592c00e83a4bf68c5452e8350e40ad2a70e9205e2333bb1a354d90ab0b",
        ),
        (
            "IamAdminAccess",
            "20873f18-6fc3-4d80-b44d-a48fad824b79",
            "569b1db93bd79eed16542aa550284574de418a1c20623c66008c368b73e0bd97",
        ),
        (
            "AuditReadAccess",
            "c63b8beb-3418-40af-9fc0-3000eb282674",
            "4149051ff10796543d7ed4582273088f83379ae70d971a5efa55a20ff155f8c2",
        ),
        (
            "WorkspaceAdminAccess",
            "7a9e219e-7f27-47a7-a008-e64a687fe44a",
            "d23eb06d02ded224fc154dc4e3c6363fedef1318932072e8ab2c7544d20499e0",
        ),
        (
            "WorkspaceViewerAccess",
            "838b8d41-fb4c-4951-a616-354c8049618f",
            "44c8d654411ab8364850071af66f496d7fef2248193981f1fa4220ce1a47882d",
        ),
        (
            "WorkspaceContributorAccess",
            "97c26999-a397-43df-a538-eb4f2757cb3d",
            "69963d4db7f3271983b65b721b9a0afdad82f6ca7bebf75d401215e2a13abab3",
        ),
        (
            "TemplateAuthorAccess",
            "34197e89-f5f2-4cff-9f0c-792c30e0664f",
            "fd559e60d9589c43e78bdf6eb175fe14634f97cf7f14500a4814915e1c483d28",
        ),
        (
            "MarketplacePublisherAccess",
            "d9b3b568-915d-4e4b-80af-4ebf19e09c85",
            "715e761a90e842ce4f85732fd3a48ceb40973a044b1c2ff04186be6c79847516",
        ),
        (
            "ComputeOperatorAccess",
            "785a1c6a-862c-4c73-ac03-e9f909f231b3",
            "3d83ff538bec871d9487d7f9602a34a21d57ec3d77af010fcd8b99219e0905af",
        ),
    ]) {
        let mut document = policy["document"].clone();
        document.sort_all_objects();
        let hash =
            aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, document.to_string().as_bytes());
        assert_eq!(policy["name"], name);
        assert_eq!(
            (
                policy["default_version_id"].as_str().unwrap(),
                hex::encode(hash.as_ref())
            ),
            (version_id, digest.to_owned()),
            "{name}: version ID and document digest must change together"
        );
    }
}

#[tokio::test]
async fn managed_policies_have_one_generated_version_and_cannot_be_changed() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let listed = request
            .get("/api/policies")
            .add_header("Authorization", &auth)
            .await;
        listed.assert_status_ok();
        let listed = listed.json::<Vec<Value>>();
        let names: Vec<&str> = listed.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, [
                "AdministratorAccess",
                "PowerUserAccess",
                "ReadOnlyAccess",
                "ViewOnlyAccess",
                "IamAdminAccess",
                "AuditReadAccess",
                "WorkspaceAdminAccess",
                "WorkspaceViewerAccess",
                "WorkspaceContributorAccess",
                "TemplateAuthorAccess",
                "MarketplacePublisherAccess",
                "ComputeOperatorAccess"
            ]);
        assert!(listed.iter().all(|p| p["managed"] == true));
        let administrator = &listed[0];
        assert_eq!(
            administrator["yrn"],
            "yrn:iam::policy/AdministratorAccess"
        );
        assert_eq!(
            administrator["document"],
            json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"*","Resource":"*"}]})
        );
        let policy_id = administrator["policy_id"].as_str().unwrap();

        let versions = request
            .get(&format!("/api/policies/{policy_id}/versions"))
            .add_header("Authorization", &auth)
            .await
            .json::<Vec<Value>>();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["version_id"], administrator["default_version_id"]);
        assert_eq!(versions[0]["version_number"], 1);
        assert_managed_versions(&listed);
        request
            .get(&format!("/api/policies/{policy_id}/versions/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        request
            .get(&format!(
                "/api/policies/{policy_id}/versions/{}",
                administrator["default_version_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .await
            .assert_status_ok();
        request
            .post(&format!("/api/policies/{policy_id}/versions"))
            .add_header("Authorization", &auth)
            .json(&json!({"document":allow("iam:ListGroups")}))
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .post(&format!(
                "/api/policies/{policy_id}/versions/{}:set-default",
                administrator["default_version_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .delete(&format!("/api/policies/{policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);

        let reader = fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await;
        let reader_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, reader).await;
        let reader_auth = format!("Bearer {reader_key}");
        request
            .get("/api/policies")
            .add_header("Authorization", &reader_auth)
            .await
            .assert_status_ok();
        request
            .post("/api/groups")
            .add_header("Authorization", &reader_auth)
            .json(&json!({"name":"denied"}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
async fn a_delegate_cannot_mint_a_policy_that_grants_everything() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let root_auth = format!("Bearer {root}");
        let create = async |auth: &str, name: &str, document: Value| {
            request
                .post("/api/policies")
                .add_header("Authorization", auth)
                .json(&json!({"name": name, "document": document}))
                .await
        };
        let delegate = create(
            &root_auth,
            "policy-author",
            fixtures::policy_document(
                "Allow",
                &["iam:CreatePolicy", "iam:CreatePolicyVersion"],
                &["*".to_owned()],
            ),
        )
        .await;
        delegate.assert_status(StatusCode::CREATED);
        let delegate_id = delegate.json::<Value>()["policy_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let member = fixtures::create_member(&request, &ctx, tenant.tenant_id, "author").await;
        request
            .put(&format!("/api/users/{}/policies/{delegate_id}", member.id))
            .add_header("Authorization", &root_auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let member_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, member.id).await;
        let member_auth = format!("Bearer {member_key}");

        let everything = allow("*");
        create(&member_auth, "mine", allow("iam:ListGroups"))
            .await
            .assert_status(StatusCode::CREATED);
        create(&member_auth, "everything", everything.clone())
            .await
            .assert_status(StatusCode::FORBIDDEN);
        let narrow = create(&root_auth, "narrow", allow("iam:ListGroups")).await;
        let narrow_id = narrow.json::<Value>()["policy_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .post(&format!("/api/policies/{narrow_id}/versions"))
            .add_header("Authorization", &member_auth)
            .json(&json!({"document": everything, "set_as_default": true}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        create(&root_auth, "everything", everything)
            .await
            .assert_status(StatusCode::CREATED);
    })
    .await;
}

#[tokio::test]
async fn a_stored_policy_with_a_managed_name_is_not_managed() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        // A row from before names were reserved ignoring case: the name alone must not make it managed.
        let legacy = yorishiro::models::iam_policies::ActiveModel {
            tenant_id: Set(tenant.tenant_id),
            name: Set("administratoraccess".to_owned()),
            name_key: Set("administratoraccess".to_owned()),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        request
            .delete(&format!("/api/policies/{}", legacy.id))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
    })
    .await;
}

/// Enabling a version that grants everything hands administrator access to every principal the policy applies to, so it follows the same rule as creating one.
#[tokio::test]
async fn switching_the_default_to_an_administrator_equivalent_version_requires_administrator_access()
 {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!(
            "Bearer {}",
            fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await
        );

        let policy = request
            .post("/api/policies")
            .add_header("Authorization", &auth)
            .json(&json!({
                "name": "switch-defaults",
                "document": fixtures::policy_document("Allow", &["iam:GetPolicy"], &["*".to_owned()])
            }))
            .await
            .json::<Value>();
        let policy_id = policy["policy_id"].as_str().unwrap().to_owned();
        let narrow_id = policy["default_version_id"].as_str().unwrap().to_owned();

        let broad = request
            .post(&format!("/api/policies/{policy_id}/versions"))
            .add_header("Authorization", &auth)
            .json(&json!({
                "document": fixtures::policy_document("Allow", &["*"], &["*".to_owned()])
            }))
            .await;
        broad.assert_status(StatusCode::CREATED);
        let broad_id = broad.json::<Value>()["version_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // The delegate may switch default versions of policies and do nothing else.
        let delegate_policy = request
            .post("/api/policies")
            .add_header("Authorization", &auth)
            .json(&json!({
                "name": "default-switchers",
                "document": fixtures::policy_document("Allow", &["iam:SetDefaultPolicyVersion"], &["*".to_owned()])
            }))
            .await
            .json::<Value>();
        let delegate_policy_id = delegate_policy["policy_id"].as_str().unwrap().to_owned();

        let user = request
            .post("/api/users")
            .add_header("Authorization", &auth)
            .json(&json!({"user_name":"switcher","password":"tenant-user-password"}))
            .await
            .json::<Value>();
        let user_id: uuid::Uuid = user["user_id"].as_str().unwrap().parse().unwrap();
        request
            .put(&format!("/api/users/{user_id}/policies/{delegate_policy_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let delegate = format!(
            "Bearer {}",
            fixtures::issue_tenant_key(&ctx, tenant.tenant_id, user_id).await
        );

        // Switching to the broad version would make the delegate an administrator.
        request
            .post(&format!(
                "/api/policies/{policy_id}/versions/{broad_id}:set-default"
            ))
            .add_header("Authorization", &delegate)
            .await
            .assert_status(StatusCode::FORBIDDEN);

        // An ordinary version still switches, so the delegate keeps the permission they were given.
        request
            .post(&format!(
                "/api/policies/{policy_id}/versions/{narrow_id}:set-default"
            ))
            .add_header("Authorization", &delegate)
            .await
            .assert_status_ok();
    })
    .await;
}
