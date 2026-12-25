//! A record is demoted, missed and restored by explicit decisions, with candidates that carry their reasons.

use axum::http::StatusCode;
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one record is followed through candidacy, demotion and restoration"
)]
async fn a_record_is_demoted_missed_and_restored_with_reasons() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(
                &json!({"name": "note", "entity_types": {"note": {"fields": {
                    "title": {"type": "string"}
                }}}}),
            )
            .await
            .assert_status(StatusCode::CREATED);
        let mut ids = Vec::new();
        for title in ["quiet", "decisive", "unrecorded"] {
            let created = request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type": "note", "data": {"title": title}}))
                .await;
            created.assert_status(StatusCode::CREATED);
            ids.push(
                created.json::<Value>()["entity_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        let declare = |id: String, outcome: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                request
                    .post("/api/entity-references")
                    .add_header("Authorization", auth)
                    .json(&json!({"references": [
                        {"entity_id": id, "scene": "chat", "outcome": outcome}
                    ]}))
                    .await
                    .assert_status(StatusCode::NO_CONTENT);
            }
        };
        let candidates = |query: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .get(&format!("/api/retention-candidates?{query}"))
                    .add_header("Authorization", auth)
                    .await;
                response.assert_status_ok();
                response
                    .json::<Vec<Value>>()
                    .into_iter()
                    .map(|candidate| {
                        (
                            candidate["entity_id"].as_str().unwrap().to_owned(),
                            candidate["reasons"].to_string(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        let record = |id: String, body: Value| {
            let request = &request;
            let auth = &auth;
            async move {
                request
                    .post(&format!("/api/entities/{id}/retention"))
                    .add_header("Authorization", auth)
                    .json(&body)
                    .await
            }
        };

        // The records have to be older than the quiet period asked for.
        yorishiro::models::_entities::entity_entities::Entity::update_many()
            .col_expr(
                yorishiro::models::_entities::entity_entities::Column::CreatedAt,
                sea_orm::sea_query::Expr::val(chrono::Utc::now() - chrono::Duration::days(2)),
            )
            .exec(&ctx.db)
            .await
            .unwrap();
        declare(ids[0].clone(), "used").await;
        declare(ids[1].clone(), "changed_decision").await;
        let demote = candidates("kind=demote&quiet_days=1").await;
        assert_eq!(
            demote.iter().map(|c| c.0.clone()).collect::<Vec<_>>(),
            [ids[0].clone()],
            "used without a changed decision only; an unrecorded record is no candidate"
        );
        assert_eq!(
            candidates("kind=demote").await,
            [] as [(String, String); 0],
            "nothing was in use for 90 days yet"
        );

        record(ids[0].clone(), json!({"event": "restored", "reason": "r"}))
            .await
            .assert_status(StatusCode::CONFLICT);
        let demoted = record(
            ids[0].clone(),
            json!({"event": "demoted", "reason": "never decides", "revisit_when": "a release"}),
        )
        .await;
        demoted.assert_status_ok();
        assert_eq!(demoted.json::<Value>()["state"], "reference");
        let found = request
            .get("/api/search?mode=keyword&query_text=quiet")
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(found["hits"][0]["retention"], "reference", "{found}");
        assert_eq!(
            candidates("kind=demote&quiet_days=1").await,
            [] as [(String, String); 0]
        );
        assert_eq!(
            candidates("kind=restore").await,
            [] as [(String, String); 0]
        );

        record(
            ids[0].clone(),
            json!({"event": "needed", "reason": "asked for it"}),
        )
        .await
        .assert_status_ok();
        let restore = candidates("kind=restore").await;
        assert_eq!(restore.len(), 1);
        assert!(restore[0].1.contains("needed: asked for it"), "{restore:?}");

        record(
            ids[0].clone(),
            json!({"event": "dismissed", "reason": "once only"}),
        )
        .await
        .assert_status_ok();
        assert_eq!(
            candidates("kind=restore").await,
            [] as [(String, String); 0]
        );
        declare(ids[0].clone(), "opened").await;
        let restore = candidates("kind=restore").await;
        assert!(
            restore[0].1.contains("came up again: opened in chat"),
            "{restore:?}"
        );

        record(
            ids[0].clone(),
            json!({"event": "folded", "reason": "settled"}),
        )
        .await
        .assert_status_ok();
        let restored = record(
            ids[0].clone(),
            json!({"event": "restored", "reason": "needed"}),
        )
        .await;
        restored.assert_status_ok();
        let restored: Value = restored.json();
        assert_eq!(restored["state"], "active", "{restored}");
        assert_eq!(
            restored["history"].as_array().unwrap().len(),
            5,
            "{restored}"
        );
        assert_eq!(restored["history"][0]["revisit_when"], "a release");
        assert_eq!(restored["last_changed_decision_at"], Value::Null);
        assert_eq!(
            candidates("kind=restore").await,
            [] as [(String, String); 0]
        );
    })
    .await;
}

#[tokio::test]
async fn a_change_to_a_related_record_raises_a_restore_candidate_page_by_page() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&json!({
                "name": "note",
                "entity_types": {"note": {"fields": {"title": {"type": "string"}}}},
                "relation_types": {"based_on": {"source": "note", "target": "note"}}
            }))
            .await
            .assert_status(StatusCode::CREATED);
        let mut ids = Vec::new();
        for title in ["source", "other source", "target"] {
            let created = request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type": "note", "data": {"title": title}}))
                .await;
            created.assert_status(StatusCode::CREATED);
            ids.push(
                created.json::<Value>()["entity_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        for source in &ids[..2] {
            request
                .post("/api/relations")
                .add_header("Authorization", &auth)
                .json(
                    &json!({"source_id": source, "target_id": ids[2], "relation_type": "based_on"}),
                )
                .await
                .assert_status(StatusCode::CREATED);
            request
                .post(&format!("/api/entities/{source}/retention"))
                .add_header("Authorization", &auth)
                .json(&json!({"event": "demoted", "reason": "quiet"}))
                .await
                .assert_status_ok();
        }
        let page = |query: &'static str| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .get(&format!("/api/retention-candidates?kind=restore{query}"))
                    .add_header("Authorization", auth)
                    .await;
                response.assert_status_ok();
                response.json::<Vec<Value>>()
            }
        };
        assert_eq!(page("").await, [] as [Value; 0]);

        request
            .put(&format!("/api/entities/{}", ids[2]))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "corrected"}}))
            .await
            .assert_status_ok();
        let first = page("&limit=1").await;
        let second = page("&limit=1&offset=1").await;
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_ne!(first[0]["entity_id"], second[0]["entity_id"]);
        assert_eq!(
            first[0]["reasons"],
            json!([format!("related record {} changed", ids[2])])
        );
    })
    .await;
}
