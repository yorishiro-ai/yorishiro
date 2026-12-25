//! A type or choice is tried beside the schema until recurrence justifies adopting it.

use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn a_trial_gathers_reasons_and_recurs_in_a_second_scene() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let record = |scene: &'static str, reason: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .post("/api/schema-trials")
                    .add_header("Authorization", auth)
                    .json(&json!({
                        "entity_type": "note", "field": "kind", "choice": "question",
                        "scene": scene, "reason": reason
                    }))
                    .await;
                response.assert_status_ok();
                response.json::<Value>()
            }
        };
        let list = |query: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .get(&format!("/api/schema-trials{query}"))
                    .add_header("Authorization", auth)
                    .await;
                response.assert_status_ok();
                response.json::<Vec<Value>>()
            }
        };

        let first = record("chat", "neither a note nor a task").await;
        assert_eq!(first["status"], "trial", "{first}");
        assert_eq!(first["recurred"], false, "{first}");
        let again = record(" chat ", "neither a note nor a task").await;
        assert_eq!(
            again["trial_id"], first["trial_id"],
            "one trial per subject"
        );
        assert_eq!(again["sighting_count"], 2, "{again}");
        assert_eq!(
            again["recurred"], false,
            "the same scene is not a recurrence"
        );
        assert_eq!(list("?recurred=true").await, [] as [Value; 0]);
        assert_eq!(list("?recurred=false").await.len(), 1);

        let elsewhere = record("review", "an open point with no owner").await;
        assert_eq!(elsewhere["scene_count"], 2, "{elsewhere}");
        assert_eq!(elsewhere["recurred"], true, "{elsewhere}");
        assert_eq!(elsewhere["reasons"][0]["count"], 2, "{elsewhere}");
        assert_eq!(elsewhere["reasons"].as_array().unwrap().len(), 2);
        assert_eq!(list("?recurred=true").await.len(), 1);

        let id = first["trial_id"].as_str().unwrap().to_owned();
        let decided = request
            .post(&format!("/api/schema-trials/{id}/decision"))
            .add_header("Authorization", &auth)
            .json(&json!({"status": "shelved", "reason": "a task covers it"}))
            .await;
        decided.assert_status_ok();
        assert!(decided.json::<Value>()["decided_at"].is_string());
        assert_eq!(list("?status=trial").await, [] as [Value; 0]);
        let later = record("chat", "neither a note nor a task").await;
        assert_eq!(later["status"], "shelved", "a sighting reopens nothing");
        assert_eq!(later["sighting_count"], 4, "{later}");

        for bad in [
            json!({"entity_type": "note", "choice": "x", "scene": "chat", "reason": "r"}),
            json!({"entity_type": "note", "scene": "two words", "reason": "r"}),
            json!({"entity_type": "note", "scene": "chat", "reason": "  "}),
        ] {
            request
                .post("/api/schema-trials")
                .add_header("Authorization", &auth)
                .json(&bad)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
        request
            .post(&format!(
                "/api/schema-trials/{}/decision",
                uuid::Uuid::new_v4()
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"status": "adopted", "reason": "r"}))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}
