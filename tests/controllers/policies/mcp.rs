use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
use crate::requests::fixtures::{TenantArgs, TestTenant};
use crate::requests::{boot_request, fixtures};
use serde_json::{Value, json};
use yorishiro::App;

#[tokio::test]
async fn policy_tag_updates_preserve_identity_and_versions_across_rest_and_mcp() {
    boot_request::<App, _, _>(|request, ctx| async move {
        use axum::http::StatusCode;
        use yorishiro::models::iam::builtin::managed_policy_id;

        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let session = initialize(&request, &tenant.api_key).await;
        let document = fixtures::policy_document("Allow", &["iam:ListGroups"], &["*".to_owned()]);
        let created = request
            .post("/api/policies")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"group-lister","document":document}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created = created.json::<Value>();
        let id = created["policy_id"].as_str().unwrap();
        let endpoint = format!("/api/policies/{id}");
        assert_eq!(created["resource_tags"], json!({}));
        assert!(created["yrn"].is_string());
        let rest_update = async |body: Value| {
            let response = request
                .patch(&endpoint)
                .add_header("Authorization", &auth)
                .json(&body)
                .await;
            response.assert_status_ok();
            response.json::<Value>()
        };
        let mcp_update = async |tags: Option<Value>| {
            let mut args = json!({"policy_id":id});
            if let Some(tags) = tags {
                args["resource_tags"] = tags;
            }
            tool_result_json(&call_tool(&request, &session, &key, "update_policy", args).await)
        };
        let rest_set =
            rest_update(json!({"resource_tags":{"Name":"Group reader","name":"ordinary"}})).await;
        assert_eq!(
            rest_set["resource_tags"],
            json!({"Name":"Group reader","name":"ordinary"})
        );
        let mcp_set = mcp_update(Some(json!({"Name":"Readers"}))).await;
        assert_eq!(
            mcp_set["resource_tags"],
            json!({"Name":"Readers","name":"ordinary"})
        );
        let rest_omit = rest_update(json!({})).await;
        let mcp_omit = mcp_update(None).await;
        for omitted in [&rest_omit, &mcp_omit] {
            assert_eq!(omitted["resource_tags"], mcp_set["resource_tags"]);
        }
        let rest_clear = rest_update(json!({"resource_tags":{"Name":null}})).await;
        let reset = mcp_update(Some(json!({"Name":"Temporary"}))).await;
        let mcp_clear = mcp_update(Some(json!({"Name":null}))).await;
        let fetched = tool_result_json(
            &call_tool(
                &request,
                &session,
                &key,
                "get_policy",
                json!({"policy_id":id}),
            )
            .await,
        );
        for cleared in [&rest_clear, &mcp_clear, &fetched] {
            assert_eq!(cleared["resource_tags"], json!({"name":"ordinary"}));
        }
        for record in [
            rest_set, mcp_set, rest_omit, mcp_omit, rest_clear, reset, mcp_clear, fetched,
        ] {
            for field in ["policy_id", "yrn", "name", "default_version_id", "document"] {
                assert_eq!(record[field], created[field], "{field} changed");
            }
        }
        let managed = managed_policy_id("AdministratorAccess").unwrap();
        request
            .patch(&format!("/api/policies/{managed}"))
            .add_header("Authorization", &auth)
            .json(&json!({"resource_tags":{"Name":"Replacement"}}))
            .await
            .assert_status(StatusCode::CONFLICT);
        let denied = call_tool(
            &request,
            &session,
            &key,
            "update_policy",
            json!({"policy_id":managed,"resource_tags":{"Name":"Replacement"}}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
    })
    .await;
}
