use crate::controllers::entities::recall::with_graph;
use crate::controllers::mcp::{call_tool, tool_result_json};
use serde_json::{Value, json};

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
