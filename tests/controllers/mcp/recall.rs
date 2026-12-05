use std::time::Duration;

use serde_json::{Value, json};
use yorishiro::App;

use super::{call_tool, initialize, tool_result_json};
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[expect(
    clippy::future_not_send,
    reason = "the test server uses thread-local HTTP futures"
)]
async fn with_graph<F, Fut>(test: F)
where
    F: FnOnce(loco_rs::TestServer, String, String) -> Fut,
    Fut: Future<Output = ()>,
{
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let response = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "create_schema",
            json!({"definition": {
                "name": "chain",
                "entity_types": {"node": {"fields": {
                    "title": {"type": "string", "required": true, "x-embed": true},
                    "private": {"type": "string"}
                }}},
                "relation_types": {"links_to": {"source": "node", "target": "node"}}
            }}),
        )
        .await;
        let _ = tool_result_json(&response);
        test(request, session, tenant.api_key).await;
    })
    .await;
}

#[tokio::test]
async fn recall_context_preserves_depth_projection_and_deduplication() {
    with_graph(|request, session, key| async move {
        let tool = async |name, args| {
            tool_result_json(&call_tool(&request, &session, &key, name, args).await)
        };
        let node = async |title| {
            tool(
                "create_entity",
                json!({
                    "schema_name": "chain", "entity_type": "node",
                    "data": {"title": title, "private": "hidden"}
                }),
            )
            .await["entity_id"]
                .clone()
        };
        let root = node("root").await;
        let isolated = tokio::time::timeout(
            Duration::from_secs(5),
            tool(
                "recall_entity_context",
                json!({"entity_id":root, "depth":2}),
            ),
        )
        .await
        .expect("recall of an isolated node");
        assert_eq!(isolated["entity"]["entity_id"], root);
        assert_eq!(isolated["relations"], json!([]));

        let mid = node("mid").await;
        let leaf = node("leaf").await;
        let unreached = node("unreached").await;
        let link = async |source: &Value, target: &Value| {
            tool(
                "create_relation",
                json!({
                    "source_id":source, "target_id":target, "relation_type":"links_to"
                }),
            )
            .await
        };
        link(&root, &mid).await;
        link(&mid, &leaf).await;
        link(&leaf, &mid).await;
        link(&leaf, &unreached).await;
        let bounded = tool(
            "recall_entity_context",
            json!({"entity_id":root,"limit":1,"depth":2}),
        )
        .await;
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["relations"].as_array().unwrap().len(), 2);

        link(&root, &root).await;
        let shallow = tool("recall_entity_context", json!({"entity_id":root,"limit":2})).await;
        assert_eq!(shallow["truncated"], false);
        assert_eq!(shallow["entity"]["data"]["private"], "hidden");
        assert_eq!(shallow["relations"].as_array().unwrap().len(), 1);
        assert_eq!(shallow["relations"][0]["neighbor"]["entity_id"], mid);
        assert_eq!(
            shallow["relations"][0]["neighbor"]["data"],
            json!({"title":"mid"})
        );

        let full = tool(
            "recall_entity_context",
            json!({"entity_id":root,"full":true,"depth":2}),
        )
        .await;
        let neighbors = full["relations"].as_array().unwrap();
        assert_eq!(neighbors.len(), 2);
        for (id, hop) in [(mid, 1), (leaf, 2)] {
            let relation = neighbors
                .iter()
                .find(|r| r["neighbor"]["entity_id"] == id)
                .unwrap();
            assert_eq!(relation["hop_distance"], hop);
            assert_eq!(relation["neighbor"]["data"]["private"], "hidden");
        }
    })
    .await;
}

#[tokio::test]
async fn recall_reports_truncation_at_the_maximum_limit() {
    with_graph(|request, session, key| async move {
        let tool = async |name, args| {
            tool_result_json(&call_tool(&request, &session, &key, name, args).await)
        };
        let node = async || {
            tool(
                "create_entity",
                json!({
                    "schema_name":"chain", "entity_type":"node", "data":{"title":"node"}
                }),
            )
            .await["entity_id"]
                .clone()
        };
        let root = node().await;
        for count in 1..=201 {
            let target = node().await;
            tool(
                "create_relation",
                json!({
                    "source_id":root, "target_id":target, "relation_type":"links_to"
                }),
            )
            .await;
            if count >= 200 {
                let result = tool(
                    "recall_entity_context",
                    json!({"entity_id":root,"limit":200}),
                )
                .await;
                assert_eq!(result["relations"].as_array().unwrap().len(), 200);
                assert_eq!(result["truncated"], count > 200);
            }
        }
    })
    .await;
}
