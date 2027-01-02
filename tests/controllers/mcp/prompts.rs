use crate::controllers::mcp::{initialize, mcp_call};
use crate::requests::{boot_request, fixtures::TestTenant};
use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::models::iam::policy::Action;

#[tokio::test]
async fn the_prompts_are_listed_and_filled() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let session = initialize(&request, &tenant.api_key).await;
        let listed = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "prompts/list",
            json!({}),
        )
        .await;
        let prompts = listed["result"]["prompts"].as_array().expect("prompts");
        assert!(
            prompts
                .iter()
                .any(|prompt| prompt["name"] == "design_schema"),
            "{listed}"
        );

        let got = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            3,
            "prompts/get",
            json!({"name": "design_schema", "arguments": {"purpose": "a reading list"}}),
        )
        .await;
        let text = got["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("a reading list"), "{got}");

        let missing = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            4,
            "prompts/get",
            json!({"name": "design_schema", "arguments": {}}),
        )
        .await;
        assert!(missing["error"].is_object(), "{missing}");

        let fill = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            5,
            "prompts/get",
            json!({"name": "fill_missing_fields"}),
        )
        .await;
        let text = fill["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("get_entity_drift"), "{fill}");
        assert!(text.contains("patch_entity"), "{fill}");
        assert!(!text.contains("update_entity"), "{fill}");

        let permissions = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            6,
            "prompts/get",
            json!({"name": "recommended_permissions", "arguments": {"profile": "memory_operation"}}),
        )
        .await;
        let text = permissions["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("entity:RecordEntityReference"), "{permissions}");
        assert!(!text.contains("DeleteEntity"), "{permissions}");
        assert!(!text.contains("iam:"), "{permissions}");

        let unknown = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            7,
            "prompts/get",
            json!({"name": "recommended_permissions", "arguments": {"profile": "root"}}),
        )
        .await;
        assert!(unknown["error"].is_object(), "{unknown}");
    })
    .await;
}

/// The documents the prompt prints must be accepted as policies, with only the workspace statement narrowed to one workspace.
#[tokio::test]
async fn recommended_permission_documents_are_accepted_as_policies() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let root =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let session = initialize(&request, &tenant.api_key).await;
        for (index, profile) in ["memory_operation", "template_reader"]
            .into_iter()
            .enumerate()
        {
            let got = mcp_call(
                &request,
                &session,
                &tenant.api_key,
                10 + i64::try_from(index).unwrap(),
                "prompts/get",
                json!({"name": "recommended_permissions", "arguments": {"profile": profile}}),
            )
            .await;
            let text = got["result"]["messages"][0]["content"]["text"]
                .as_str()
                .expect("text");
            let start = text.find(&format!("{profile}:\n")).unwrap() + profile.len() + 2;
            let mut document: Value =
                serde_json::from_str(text[start..].trim()).expect("a policy document");
            let create = |name: &str, document: &Value| {
                request
                    .post("/api/policies")
                    .add_header("Authorization", format!("Bearer {root}"))
                    .json(&json!({"name": name, "document": document}))
            };
            create(profile, &document)
                .await
                .assert_status(axum::http::StatusCode::CREATED);
            let workspace_yrn =
                format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id);
            let statements = document["Statement"].as_array_mut().unwrap();
            for statement in statements.iter_mut() {
                let workspace_scoped = statement["Action"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(Action::parse)
                    .all(|action| !action.is_tenant_scoped());
                if workspace_scoped {
                    statement["Resource"] = json!(workspace_yrn);
                }
            }
            create(&format!("{profile}-narrowed"), &document)
                .await
                .assert_status(axum::http::StatusCode::CREATED);
        }

        let wrong = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            20,
            "prompts/get",
            json!({"name": "recommended_permissions", "arguments": {"profile": 7}}),
        )
        .await;
        assert!(wrong["error"].is_object(), "{wrong}");
    })
    .await;
}
