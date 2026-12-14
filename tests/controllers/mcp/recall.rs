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
                    "entity_type": "node",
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
async fn recall_honors_limits_above_two_hundred() {
    with_graph(|request, session, key| async move {
        let tool = async |name, args| {
            tool_result_json(&call_tool(&request, &session, &key, name, args).await)
        };
        let node = async || {
            tool(
                "create_entity",
                json!({
                    "entity_type":"node", "data":{"title":"node"}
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
        for limit in [201, i64::MAX] {
            let result = tool(
                "recall_entity_context",
                json!({"entity_id":root,"limit":limit}),
            )
            .await;
            assert_eq!(result["relations"].as_array().unwrap().len(), 201);
            assert_eq!(result["truncated"], false);
        }
        for limit in [None, Some(0), Some(-1), Some(201), Some(i64::MAX)] {
            let root_id = root.as_str().unwrap();
            let mut arguments = json!({"entity_id": root});
            let path = limit.map_or_else(
                || format!("/api/entities/{root_id}/recall"),
                |limit| {
                    arguments["limit"] = json!(limit);
                    format!("/api/entities/{root_id}/recall?limit={limit}")
                },
            );
            let rest = request
                .get(&path)
                .add_header("Authorization", format!("Bearer {key}"))
                .await;
            rest.assert_status_ok();
            assert_eq!(
                rest.json::<Value>(),
                tool("recall_entity_context", arguments).await
            );
        }
    })
    .await;
}

#[tokio::test]
async fn generated_entity_list_uses_rest_pagination_and_filtering() {
    with_graph(|request, session, key| async move {
        for title in ["same & value", "same & value", "other"] {
            tool_result_json(
                &call_tool(
                    &request,
                    &session,
                    &key,
                    "create_entity",
                    json!({"entity_type":"node", "data":{"title":title}}),
                )
                .await,
            );
        }
        for (limit, offset, version, count) in [
            (None, None, None, 2),
            (Some(0), Some(-1), Some(1), 1),
            (Some(500), Some(1), Some(1), 1),
            (None, None, Some(2), 0),
        ] {
            let mut body = json!({"filter":{"title":"same & value"}});
            let mut rest = request
                .get("/api/entities")
                .add_header("Authorization", format!("Bearer {key}"))
                .add_query_param("filter", r#"{"title":"same & value"}"#);
            if let Some(limit) = limit {
                body["limit"] = json!(limit);
                rest = rest.add_query_param("limit", limit);
            }
            if let Some(offset) = offset {
                body["offset"] = json!(offset);
                rest = rest.add_query_param("offset", offset);
            }
            if let Some(version) = version {
                body["schema_version"] = json!(version);
                rest = rest.add_query_param("schema_version", version);
            }
            let rest = rest.await;
            rest.assert_status_ok();
            let mcp = call_tool(&request, &session, &key, "list_entities", body).await;
            let result = tool_result_json(&mcp);
            assert_eq!(result, rest.json::<Value>());
            assert_eq!(result.as_array().unwrap().len(), count);
        }
    })
    .await;
}

#[tokio::test]
async fn generated_relation_list_uses_rest_status_filter_and_pagination() {
    with_graph(|request, session, key| async move {
        let tool = async |name, args| {
            tool_result_json(&call_tool(&request, &session, &key, name, args).await)
        };
        let node = async |title| {
            tool("create_entity", json!({"entity_type":"node","data":{"title":title}}))
                .await["entity_id"]
                .clone()
        };
        let source = node("source").await;
        for title in ["first", "second", "third"] {
            let target = node(title).await;
            let relation = tool("create_relation", json!({
                "relation_type":"links_to","source_id":source,"target_id":target
            })).await;
            if title != "third" {
                let id = relation["relation_id"].clone();
                let updated = tool("update_relation", json!({"relation_id":id,"status":"deprecated"})).await;
                assert_eq!(updated["status"], "deprecated");
            }
        }
        let rest = request.get("/api/relations")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_query_param("source_id", source.as_str().unwrap())
            .add_query_param("relation_type", "links_to")
            .add_query_param("status", "deprecated")
            .add_query_param("limit", 500)
            .add_query_param("offset", 1)
            .await;
        rest.assert_status_ok();
        let mcp = tool("list_relations", json!({
            "source_id":source,"relation_type":"links_to","status":"deprecated","limit":500,"offset":1
        })).await;
        assert_eq!(mcp, rest.json::<Value>());
        assert_eq!(mcp.as_array().unwrap().len(), 1);
    })
    .await;
}
