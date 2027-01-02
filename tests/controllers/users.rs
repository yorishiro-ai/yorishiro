use crate::requests::boot_request;
use crate::requests::fixtures::TestTenant;
use axum::http::StatusCode;
use yorishiro::App;
mod mcp;

#[tokio::test]
async fn root_removal_conflicts_and_preserves_the_root() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use yorishiro::models::_entities::tenant_memberships::Column;
    use yorishiro::models::tenant_memberships;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        request
            .delete(&format!("/api/users/{}", tenant.owner_id))
            .add_header("Authorization", format!("Bearer {root_key}"))
            .await
            .assert_status(StatusCode::CONFLICT);
        let _membership = tenant_memberships::Entity::find()
            .filter(Column::TenantId.eq(tenant.tenant_id))
            .filter(Column::UserId.eq(tenant.owner_id))
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("root membership survives");
        let root =
            yorishiro::models::_entities::iam_tenant_roots::Entity::find_by_id(tenant.tenant_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .expect("root row survives");
        assert_eq!(root.user_id, tenant.owner_id);
    })
    .await;
}

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one user is created, read, changed, signed in and deleted"
)]
async fn users_are_created_read_updated_and_deleted_by_id() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = bearer(&root_key);
        request
            .put(&format!("/api/users/{}/login-profile", tenant.owner_id))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"password":"must-not-replace-root-password"}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        request
            .delete(&format!("/api/users/{}", tenant.owner_id))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        let create = |body: serde_json::Value| {
            request
                .post("/api/users")
                .add_header("Authorization", &auth)
                .json(&body)
        };
        let password = "tenant-user-password";
        let created =
            create(serde_json::json!({"user_name":"Alice.Smith","password":password})).await;
        created.assert_status(StatusCode::CREATED);
        let body: serde_json::Value = created.json();
        assert!(body["email"].is_null());
        assert_eq!(body["user_name"], "Alice.Smith");
        assert_eq!(
            body["yrn"],
            format!("yrn:iam:{}:user/Alice.Smith", tenant.tenant_id)
        );
        let user_id = body["user_id"].as_str().unwrap().to_owned();

        for (name, status) in [
            ("alice.smith", StatusCode::CONFLICT),
            ("has space", StatusCode::UNPROCESSABLE_ENTITY),
            ("", StatusCode::UNPROCESSABLE_ENTITY),
            (&"n".repeat(65), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            create(serde_json::json!({"user_name":name,"password":password}))
                .await
                .assert_status(status);
        }
        create(serde_json::json!({"user_name":"short-password","password":"short"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        create(serde_json::json!({"user_name":"ok+=,.@_-name","password":password}))
            .await
            .assert_status(StatusCode::CREATED);
        let tagged = create(serde_json::json!({
            "user_name":"tagged","password":password,
            "resource_tags":{"Name":"Tagged User","team":"ops"},
        }))
        .await;
        tagged.assert_status(StatusCode::CREATED);
        assert_eq!(
            tagged.json::<serde_json::Value>()["resource_tags"],
            serde_json::json!({"Name":"Tagged User","team":"ops"})
        );
        create(serde_json::json!({
            "user_name":"badly-tagged","password":password,
            "resource_tags":{"yrn:owner":"x"},
        }))
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        create(serde_json::json!({
            "user_name":"display-alias","password":password,"display_name":"Alias",
        }))
        .await
        .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        let listed = request
            .get("/api/users")
            .add_header("Authorization", &auth)
            .await;
        listed.assert_status_ok();
        let listed = listed.json::<Vec<serde_json::Value>>();
        assert!(listed.iter().any(|user| user["user_id"] == user_id));
        assert!(
            listed
                .iter()
                .all(|user| user["user_id"] != tenant.owner_id.to_string()),
            "the tenant root is not listed"
        );
        let fetched = request
            .get(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .await;
        fetched.assert_status_ok();
        assert_eq!(fetched.json::<serde_json::Value>()["user_id"], user_id);
        request
            .get(&format!("/api/users/{}", uuid::Uuid::new_v4()))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);

        let updated = request
            .patch(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":"Alice","department":"finance"}}))
            .await;
        updated.assert_status_ok();
        let updated = updated.json::<serde_json::Value>();
        assert_eq!(
            updated["resource_tags"],
            serde_json::json!({"Name":"Alice","department":"finance"})
        );
        assert_eq!(updated["user_id"], body["user_id"]);
        assert_eq!(updated["yrn"], body["yrn"]);
        request
            .patch(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"display_name":"must not save","yrn":"replacement"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let omitted = request
            .patch(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({}))
            .await;
        omitted.assert_status_ok();
        assert_eq!(
            omitted.json::<serde_json::Value>()["resource_tags"],
            updated["resource_tags"],
        );
        let cleared = request
            .patch(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"resource_tags":{"Name":null}}))
            .await;
        cleared.assert_status_ok();
        let cleared = cleared.json::<serde_json::Value>();
        assert_eq!(cleared["resource_tags"], serde_json::json!({"department":"finance"}));
        assert_eq!(cleared["user_id"], body["user_id"]);
        assert_eq!(cleared["yrn"], body["yrn"]);
        let patch = |tags: serde_json::Value| {
            request
                .patch(&format!("/api/users/{user_id}"))
                .add_header("Authorization", &auth)
                .json(&serde_json::json!({"resource_tags": tags}))
        };
        // A user's tag keys ignore case: DEPARTMENT replaces department and keeps the new spelling.
        let replaced = patch(serde_json::json!({"DEPARTMENT":"ops"})).await;
        replaced.assert_status_ok();
        assert_eq!(
            replaced.json::<serde_json::Value>()["resource_tags"],
            serde_json::json!({"DEPARTMENT":"ops"})
        );
        for rejected in [
            serde_json::json!({"Team":"a","team":"b"}),
            serde_json::json!({"yrn:owner":"x"}),
            serde_json::json!({"YRN:owner":"x"}),
            serde_json::json!({"bad#key":"x"}),
            serde_json::json!({"key":"x".repeat(257)}),
            serde_json::json!({"k".repeat(129):"x"}),
            serde_json::Value::Object(
                (0..50)
                    .map(|index| (format!("extra{index}"), serde_json::json!("v")))
                    .collect(),
            ),
        ] {
            patch(rejected)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let space_only = patch(serde_json::json!({"Name":" "})).await;
        space_only.assert_status_ok();
        assert_eq!(
            space_only.json::<serde_json::Value>()["resource_tags"]["Name"],
            " "
        );

        let login = |body: serde_json::Value| {
            request.post("/auth/tenant/login").json(&{
                let mut body = body;
                body["tenant_id"] = serde_json::json!(tenant.tenant_id);
                body
            })
        };
        let signed_in =
            login(serde_json::json!({"user_name":"ALICE.SMITH","password":password})).await;
        signed_in.assert_status(StatusCode::OK);
        assert_eq!(signed_in.json::<serde_json::Value>()["expires_in"], 43_200);
        let custom = login(serde_json::json!({"user_name":"alice.smith","password":password,"duration_seconds":129_600})).await;
        custom.assert_status_ok();
        assert_eq!(custom.json::<serde_json::Value>()["expires_in"], 129_600);
        login(serde_json::json!({"user_name":"alice.smith","password":password,"duration_seconds":899})).await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let old_key = signed_in.json::<serde_json::Value>()["access_key"]
            .as_str()
            .unwrap()
            .to_owned();
        login(serde_json::json!({"user_name":"alice.smith","password":"wrong-password-here"}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);

        request
            .put(&format!("/api/users/{user_id}/login-profile"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"password":"replacement-password"}))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get("/api/users")
            .add_header("Authorization", &bearer(&old_key))
            .await
            // A password change keeps issued sessions; this one has no grant to list users.
            .assert_status(StatusCode::FORBIDDEN);
        login(serde_json::json!({"user_name":"alice.smith","password":password}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        login(serde_json::json!({"user_name":"alice.smith","password":"replacement-password"}))
            .await
            .assert_status(StatusCode::OK);

        request
            .delete(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("/api/users/{user_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        login(serde_json::json!({"user_name":"alice.smith","password":"another-replacement"}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn deleting_a_user_removes_iam_associations_and_revokes_keys() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let auth = bearer(&root_key);
        let user = request
            .post("/api/users")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"user_name":"bob","password":"tenant-user-password"}))
            .await;
        user.assert_status(StatusCode::CREATED);
        let user_id = user.json::<serde_json::Value>()["user_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let group = request
            .post("/api/groups")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"name":"staff"}))
            .await;
        group.assert_status(StatusCode::CREATED);
        let group_id = group.json::<serde_json::Value>()["group_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let membership = format!("/api/groups/{group_id}/members/{user_id}");
        request
            .put(&membership)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let policy = crate::requests::fixtures::create_policy(
            &request,
            &auth,
            "readers",
            &crate::requests::fixtures::policy_document(
                "Allow",
                &["iam:ListGroups"],
                &["*".to_owned()],
            ),
        )
        .await;
        let attachment = format!("/api/users/{user_id}/policies/{policy}");
        request
            .put(&attachment)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let key = crate::requests::fixtures::issue_tenant_key(
            &ctx,
            tenant.tenant_id,
            user_id.parse().unwrap(),
        )
        .await;
        let user_path = format!("/api/users/{user_id}");
        request
            .delete(&user_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&user_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        request
            .get("/api/caller-identity")
            .add_header("Authorization", bearer(&key))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let group = request
            .get(&format!("/api/groups/{group_id}"))
            .add_header("Authorization", &auth)
            .await;
        group.assert_status(StatusCode::OK);
        assert_eq!(
            group.json::<serde_json::Value>()["members"],
            serde_json::json!([])
        );
    })
    .await;
}

#[tokio::test]
async fn only_the_root_may_disable_the_tenant_or_update_the_root_user() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let administrator =
            crate::requests::fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id)
                .await;
        let key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, administrator)
                .await;
        let auth = format!("Bearer {key}");
        request
            .post("/api/tenants/current/disable")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"confirmed_tenant_id":tenant.tenant_id}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        let root_path = format!("/api/users/{}", tenant.owner_id);
        let change = serde_json::json!({"resource_tags":{"Name":"renamed"}});
        request
            .patch(&root_path)
            .add_header("Authorization", &auth)
            .json(&change)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        request
            .patch(&root_path)
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&change)
            .await
            .assert_status_ok();
    })
    .await;
}

#[tokio::test]
async fn a_password_reset_leaves_the_users_sessions_working() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let member =
            crate::requests::fixtures::create_member(&request, &ctx, tenant.tenant_id, "reset")
                .await;
        let session =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, member.id).await;
        request
            .put(&format!("/api/users/{}/login-profile", member.id))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&serde_json::json!({"password":"a-brand-new-password"}))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {session}"))
            .await
            .assert_status_ok();
    })
    .await;
}

#[tokio::test]
async fn only_the_root_changes_the_root_password_and_proves_the_current_one() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let account = serde_json::json!({"email":"own-password@example.com","password":"first-root-password"});
        let signup = request.post("/auth/signup").json(&account).await;
        signup.assert_status(StatusCode::CREATED);
        let signup = signup.json::<serde_json::Value>();
        let path = format!("/api/users/{}/login-profile", signup["user_id"].as_str().unwrap());
        let login = request.post("/auth/root/login").json(&account).await;
        login.assert_status_ok();
        let root = bearer(login.json::<serde_json::Value>()["access_key"].as_str().unwrap());
        let change = |auth: &str, body: serde_json::Value| {
            request.put(&path).add_header("Authorization", auth).json(&body)
        };

        let tenant_id: uuid::Uuid = serde_json::from_value(signup["tenant_id"].clone()).unwrap();
        let admin = crate::requests::fixtures::create_member(&request, &ctx, tenant_id, "admin").await;
        crate::requests::fixtures::attach_managed_policy(
            &request, &ctx, tenant_id, admin.id, "AdministratorAccess",
        )
        .await;
        let admin = bearer(&crate::requests::fixtures::issue_tenant_key(&ctx, tenant_id, admin.id).await);
        change(&admin, serde_json::json!({"password":"second-root-password","current_password":"first-root-password"}))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        change(&root, serde_json::json!({"password":"second-root-password","current_password":"wrong-root-password"}))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        change(&root, serde_json::json!({"password":"second-root-password","current_password":"first-root-password"}))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request.post("/auth/root/login").json(&account).await.assert_status(StatusCode::UNAUTHORIZED);
        request
            .post("/auth/root/login")
            .json(&serde_json::json!({"email":"own-password@example.com","password":"second-root-password"}))
            .await
            .assert_status_ok();
    })
    .await;
}
