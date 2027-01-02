use crate::requests::boot_request;
use crate::requests::fixtures::{self, TenantArgs, TestTenant};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::time::Duration;
use yorishiro::App;
use yorishiro::models::iam::policy::Action;
mod mcp;

#[expect(
    clippy::future_not_send,
    reason = "the test server uses thread-local HTTP futures"
)]
async fn create_note(request: &loco_rs::TestServer, auth: &str, body: Value) -> Value {
    fixtures::create_entity(request, auth, &body).await
}

#[expect(
    clippy::future_not_send,
    reason = "the test server uses thread-local HTTP futures"
)]
async fn create_relation(
    request: &loco_rs::TestServer,
    auth: &str,
    source_id: &Value,
    target_id: &Value,
) -> Value {
    let response = request
        .post("/api/relations")
        .add_header("Authorization", auth)
        .json(&json!({
            "source_id": source_id,
            "target_id": target_id,
            "relation_type": "references"
        }))
        .await;
    response.assert_status(StatusCode::CREATED);
    response.json::<Value>()
}

fn parse_timestamp(value: &Value) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(value.as_str().expect("timestamp string"))
        .expect("RFC 3339 timestamp")
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one round trip covers snapshot, staleness, filtering, refresh and MCP parity"
)]
async fn relation_reference_snapshot_detects_target_changes_and_refreshes() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let source = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "source"}}),
        )
        .await;
        let target = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "target"}}),
        )
        .await;
        let relation =
            create_relation(&request, &auth, &source["entity_id"], &target["entity_id"]).await;
        let relation_id = relation["relation_id"].as_str().unwrap().to_owned();
        assert_eq!(relation["status"], "active");
        assert_eq!(relation["stale"], false);
        assert_eq!(relation["reference_version"], target["version"]);
        assert_eq!(
            parse_timestamp(&relation["reference_updated_at"]),
            parse_timestamp(&target["updated_at"])
        );
        assert!(relation["referenced_at"].is_string());

        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&format!(
                "/api/entities/{}",
                target["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "target edited"}}))
            .await
            .assert_status_ok();

        let stale = request
            .get(&format!("/api/relations/{relation_id}"))
            .add_header("Authorization", &auth)
            .await;
        stale.assert_status_ok();
        let stale = stale.json::<Value>();
        assert_eq!(stale["stale"], true);

        let listed = request
            .get("/api/relations")
            .add_query_param("stale", true)
            .add_header("Authorization", &auth)
            .await;
        listed.assert_status_ok();
        let listed = listed.json::<Vec<Value>>();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["relation_id"], relation_id);
        let fresh = request
            .get("/api/relations")
            .add_query_param("stale", false)
            .add_header("Authorization", &auth)
            .await;
        fresh.assert_status_ok();
        assert_eq!(fresh.json::<Vec<Value>>(), Vec::<Value>::new());

        // The stale report aggregates what the filter lists.
        let report = request
            .get("/api/relations/stale")
            .add_header("Authorization", &auth)
            .await;
        report.assert_status_ok();
        let report = report.json::<Value>();
        assert_eq!(report["total"], 1);
        assert_eq!(
            report["by_type"][0]["relation_type"],
            listed[0]["relation_type"]
        );
        assert_eq!(report["by_type"][0]["count"], 1);
        assert!(report["oldest"].is_string());
        assert_eq!(report["items"][0]["relation_id"], relation_id);
        // Without versioning the snapshot's version is the current one, so there is nothing to compare.
        assert_eq!(report["items"][0]["reason"], "history_unavailable");
        assert_ne!(
            report["items"][0]["target_updated_at"],
            report["items"][0]["referenced_at"]
        );

        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let mcp_stale = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_relations",
            json!({"stale": true}),
        )
        .await;
        assert_eq!(
            super::mcp::tool_result_json(&mcp_stale),
            Value::Array(listed)
        );
        let mcp_report = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_stale_relations",
            json!({}),
        )
        .await;
        assert_eq!(super::mcp::tool_result_json(&mcp_report)["total"], 1);

        let refreshed = request
            .patch(&format!("/api/relations/{relation_id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"refresh_reference": true}))
            .await;
        refreshed.assert_status_ok();
        let refreshed = refreshed.json::<Value>();
        assert_eq!(refreshed["stale"], false);
        let edited_target = request
            .get(&format!(
                "/api/entities/{}",
                target["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(refreshed["reference_version"], edited_target["version"]);
        assert_eq!(
            parse_timestamp(&refreshed["reference_updated_at"]),
            parse_timestamp(&edited_target["updated_at"])
        );
        let listed = request
            .get("/api/relations")
            .add_query_param("stale", true)
            .add_header("Authorization", &auth)
            .await
            .json::<Vec<Value>>();
        assert_eq!(listed, Vec::<Value>::new());
        let report = request
            .get("/api/relations/stale")
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(report["total"], 0);
        let fresh = request
            .get("/api/relations")
            .add_query_param("stale", false)
            .add_header("Authorization", &auth)
            .await
            .json::<Vec<Value>>();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0]["relation_id"], relation_id);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one round trip covers the verification stamp, demotion rules and MCP parity"
)]
async fn relation_verification_stamp_demotion_requires_reason_and_does_not_promote() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let source = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "source"}}),
        )
        .await;
        let target = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "target"}}),
        )
        .await;
        let relation =
            create_relation(&request, &auth, &source["entity_id"], &target["entity_id"]).await;
        let relation_id = relation["relation_id"].as_str().unwrap().to_owned();
        let endpoint = format!("/api/relations/{relation_id}");
        let patch = async |body: Value| {
            request
                .patch(&endpoint)
                .add_header("Authorization", &auth)
                .json(&body)
                .await
        };

        patch(json!({"verification_method": " "}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        patch(json!({}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let verified = patch(json!({
            "verification_method": "compared with source system",
            "doubt_after": "2027-02-01"
        }))
        .await;
        verified.assert_status_ok();
        let verified = verified.json::<Value>();
        assert_eq!(verified["status"], "active");
        assert_eq!(verified["verified_by"], tenant.owner_id.to_string());
        assert_eq!(
            verified["verification_method"],
            "compared with source system"
        );
        assert_eq!(verified["doubt_after"], "2027-02-01");
        assert!(verified["verified_at"].is_string());

        patch(json!({"status": "reference"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        patch(json!({"status": "active", "demotion_reason": "other"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let demoted = patch(json!({
            "status": "reference",
            "demotion_reason": "source_changed"
        }))
        .await;
        demoted.assert_status_ok();
        let demoted = demoted.json::<Value>();
        assert_eq!(demoted["status"], "reference");
        assert_eq!(demoted["demotion_reason"], "source_changed");
        assert!(demoted["demoted_at"].is_string());
        assert_eq!(demoted["verified_by"], tenant.owner_id.to_string());

        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&format!(
                "/api/entities/{}",
                target["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "target edited"}}))
            .await
            .assert_status_ok();
        let refreshed = patch(json!({"refresh_reference": true})).await;
        refreshed.assert_status_ok();
        let refreshed = refreshed.json::<Value>();
        assert_eq!(refreshed["status"], "reference");
        assert_eq!(refreshed["demotion_reason"], "source_changed");
        assert_eq!(refreshed["stale"], false);

        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let mcp_updated = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "update_relation",
            json!({
                "relation_id": relation_id,
                "verification_method": "checked through MCP",
                "doubt_after": "2027-03-01"
            }),
        )
        .await;
        let updated = super::mcp::tool_result_json(&mcp_updated);
        assert_eq!(updated["status"], "reference");
        assert_eq!(updated["verification_method"], "checked through MCP");
        assert_eq!(updated["doubt_after"], "2027-03-01");
        assert_eq!(updated["verified_by"], tenant.owner_id.to_string());
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one round trip verifies provenance, relation snapshots, and their export and import"
)]
async fn provenance_surfaces_in_recall_and_round_trips_through_export() {
    let provenance = json!({
        "origin_kind": "researched",
        "authority": "unverified",
        "permitted_use": "open_only",
        "usable_scope": "internal policy review",
        "invalidating_events": ["source superseded"],
        "unverified_scopes": [{
            "scope": "external jurisdictions",
            "reason": "not checked"
        }]
    });
    let target_provenance = json!({
        "origin_kind": "absent",
        "authority": "unverified",
        "permitted_use": "open_only",
        "unverified_scopes": [{
            "scope": "primary evidence",
            "reason": "record could not be located"
        }]
    });
    boot_request::<App, _, _>(move |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let source = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "source"}, "provenance": provenance}),
        )
        .await;
        assert_eq!(source["provenance"], provenance);
        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let created_target = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "create_entity",
            json!({
                "entity_type": "note",
                "data": {"title": "target"},
                "provenance": target_provenance
            }),
        )
        .await;
        let target = super::mcp::tool_result_json(&created_target);
        assert_eq!(target["provenance"], target_provenance);
        let relation =
            create_relation(&request, &auth, &source["entity_id"], &target["entity_id"]).await;
        let relation_id = relation["relation_id"].as_str().unwrap().to_owned();
        let verified = request
            .patch(&format!("/api/relations/{relation_id}"))
            .add_header("Authorization", &auth)
            .json(&json!({
                "verification_method": "first-hand check",
                "doubt_after": "2027-04-01"
            }))
            .await;
        verified.assert_status_ok();
        let verified = verified.json::<Value>();

        let recall = request
            .get(&format!(
                "/api/entities/{}/recall",
                source["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .await;
        recall.assert_status_ok();
        let recall = recall.json::<Value>();
        assert_eq!(recall["entity"]["provenance"], provenance);
        assert_eq!(
            recall["relations"][0]["neighbor"]["provenance"],
            target_provenance
        );
        let mcp_recall = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "recall_entity_context",
            json!({"entity_id": source["entity_id"]}),
        )
        .await;
        assert_eq!(super::mcp::tool_result_json(&mcp_recall), recall);

        let preserved = request
            .put(&format!(
                "/api/entities/{}",
                source["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "source updated"}}))
            .await;
        preserved.assert_status_ok();
        assert_eq!(preserved.json::<Value>()["provenance"], provenance);
        let decided = json!({
            "origin_kind": "decided",
            "authority": "unverified",
            "permitted_use": "open_only",
            "usable_scope": "team policy",
            "invalidating_events": ["policy revised"]
        });
        let updated = request
            .put(&format!(
                "/api/entities/{}",
                source["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "source updated"}, "provenance": decided}))
            .await;
        updated.assert_status_ok();
        assert_eq!(updated.json::<Value>()["provenance"], decided);

        // The second target is edited after its relation snapshot, so that relation stays stale after import.
        let target_b = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "target b"}}),
        )
        .await;
        let stale_relation = create_relation(
            &request,
            &auth,
            &source["entity_id"],
            &target_b["entity_id"],
        )
        .await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&format!(
                "/api/entities/{}",
                target_b["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "target b edited"}}))
            .await
            .assert_status_ok();

        let export = request
            .get("/api/export")
            .add_header("Authorization", &auth)
            .await;
        export.assert_status_ok();
        let export_body = export.text();
        let destination = { fixtures::create_workspace(&ctx, tenant.tenant_id, "restored").await };
        let key = fixtures::issue_access_key(&ctx, destination.id, tenant.owner_id).await;
        let destination_auth = format!("Bearer {key}");
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &destination_auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .text(export_body)
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let job_id = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            job_id,
            &key,
            &format!("/api/import-jobs/{job_id}"),
        )
        .await;

        let imported_entities = request
            .get("/api/entities?entity_type=note")
            .add_header("Authorization", &destination_auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        imported_entities.assert_status_ok();
        let imported_entities = imported_entities.json::<Vec<Value>>();
        let imported_source = imported_entities
            .iter()
            .find(|row| row["data"]["title"] == "source updated")
            .unwrap();
        assert_eq!(imported_source["provenance"], decided);
        let imported_target_b = imported_entities
            .iter()
            .find(|row| row["data"]["title"] == "target b edited")
            .unwrap();

        let imported_relations = request
            .get("/api/relations")
            .add_header("Authorization", &destination_auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        imported_relations.assert_status_ok();
        let imported_relations = imported_relations.json::<Vec<Value>>();
        let imported_relation = imported_relations
            .iter()
            .find(|row| {
                row["target_id"] != imported_target_b["entity_id"]
                    && row["source_id"] == imported_source["entity_id"]
            })
            .unwrap();
        assert_eq!(imported_relation["stale"], false);
        assert_eq!(imported_relation["status"], "active");
        assert_eq!(
            imported_relation["verification_method"],
            verified["verification_method"]
        );
        // Who verified and when cannot be carried by a document, which could claim anyone.
        assert!(imported_relation["verified_by"].is_null());
        assert!(imported_relation["verified_at"].is_null());
        assert_eq!(imported_relation["doubt_after"], verified["doubt_after"]);
        assert!(imported_relation["referenced_at"].is_string());
        let imported_stale = imported_relations
            .iter()
            .find(|row| row["target_id"] == imported_target_b["entity_id"])
            .unwrap();
        assert_eq!(imported_stale["source_id"], imported_source["entity_id"]);
        assert_eq!(imported_stale["stale"], true);
        assert_ne!(imported_stale["relation_id"], stale_relation["relation_id"]);
    })
    .await;
}

#[tokio::test]
async fn a_change_only_in_an_exempt_field_leaves_relations_fresh() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let mut schema = fixtures::general_notes();
        let note = &mut schema["entity_types"]["note"]["fields"];
        note["last_seen"] = json!({"type": "string", "x-stale": false});
        fixtures::create_schema(&request, &auth, &schema).await;
        let source = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "source"}}),
        )
        .await;
        let target = create_note(
            &request,
            &auth,
            json!({"entity_type": "note", "data": {"title": "target"}}),
        )
        .await;
        let target_path = format!("/api/entities/{}", target["entity_id"].as_str().unwrap());
        let relation =
            create_relation(&request, &auth, &source["entity_id"], &target["entity_id"]).await;
        let relation_path = format!(
            "/api/relations/{}",
            relation["relation_id"].as_str().unwrap()
        );
        let stale_of = || async {
            let response = request
                .get(&relation_path)
                .add_header("Authorization", &auth)
                .await;
            response.assert_status_ok();
            response.json::<Value>()["stale"].clone()
        };
        let listed = |stale: bool| {
            let request = &request;
            let auth = &auth;
            async move {
                request
                    .get("/api/relations")
                    .add_query_param("stale", stale)
                    .add_header("Authorization", auth)
                    .await
                    .json::<Vec<Value>>()
                    .len()
            }
        };

        // A visit time is the case the exemption exists for.
        for visit in ["monday", "tuesday"] {
            tokio::time::sleep(Duration::from_millis(2)).await;
            request
                .put(&target_path)
                .add_header("Authorization", &auth)
                .json(&json!({"data": {"title": "target", "last_seen": visit}}))
                .await
                .assert_status_ok();
            assert_eq!(stale_of().await, false, "after visiting on {visit}");
        }
        assert_eq!(listed(false).await, 1);
        assert_eq!(listed(true).await, 0);
        let report = request
            .get("/api/relations/stale")
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(report["total"], 0, "{report}");

        // A change to a counted field still makes it stale, and the visit after it does not undo that.
        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&target_path)
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "target edited", "last_seen": "tuesday"}}))
            .await
            .assert_status_ok();
        assert_eq!(stale_of().await, true);
        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&target_path)
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "target edited", "last_seen": "friday"}}))
            .await
            .assert_status_ok();
        assert_eq!(stale_of().await, true, "a later visit does not clear it");
        assert_eq!(listed(true).await, 1);

        // Refreshing takes a new snapshot, which later visits keep fresh.
        request
            .patch(&relation_path)
            .add_header("Authorization", &auth)
            .json(&json!({"refresh_reference": true}))
            .await
            .assert_status_ok();
        assert_eq!(stale_of().await, false);
        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&target_path)
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "target edited", "last_seen": "sunday"}}))
            .await
            .assert_status_ok();
        assert_eq!(stale_of().await, false);
    })
    .await;
}

/// The stale report says what changed in each target, and only to a caller who may read its versions.
#[tokio::test]
async fn stale_report_explains_what_changed_in_each_target() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .put(&format!(
                "/api/workspaces/{}/versioning",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let note = |title: &str| json!({"entity_type": "note", "data": {"title": title}});
        let mut ids = Vec::new();
        for title in ["first", "second", "edited", "rewritten", "moved"] {
            ids.push(create_note(&request, &auth, note(title)).await["entity_id"].clone());
        }
        let [first, second, edited, rewritten, moved] = ids.try_into().unwrap();
        for (source, target) in [
            (&first, &edited),
            (&second, &edited),
            (&first, &rewritten),
            (&first, &moved),
        ] {
            create_relation(&request, &auth, source, target).await;
        }
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;

        tokio::time::sleep(Duration::from_millis(2)).await;
        for (target, title) in [
            (&edited, "edited again"),
            (&rewritten, "rewritten"),
            (&moved, "moved"),
        ] {
            request
                .put(&format!("/api/entities/{}", target.as_str().unwrap()))
                .add_header("Authorization", &auth)
                .json(&json!({"data": {"title": title}}))
                .await
                .assert_status_ok();
        }
        // `edited` changes data and schema, `moved` the schema only.
        move_to_schema_version_2(&ctx, &[&edited, &moved]).await;

        let report = request
            .get("/api/relations/stale")
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(
            report["by_reason"],
            json!([
                {"reason": "data_changed", "count": 2},
                {"reason": "schema_changed", "count": 1},
                {"reason": "content_unchanged", "count": 1},
            ])
        );
        assert_eq!(
            report["changes"][0],
            json!({
                "target_id": edited,
                "reference_version": 1,
                "count": 2,
                "reason": "data_changed",
                "changed_fields": ["title"],
                "schema_changed": true,
            })
        );
        for item in report["items"].as_array().unwrap() {
            let (reason, fields) = if item["target_id"] == edited {
                ("data_changed", json!(["title"]))
            } else if item["target_id"] == moved {
                ("schema_changed", json!([]))
            } else {
                ("content_unchanged", json!([]))
            };
            assert_eq!(item["reason"], reason, "{item}");
            assert_eq!(item["changed_fields"], fields, "{item}");
            assert_eq!(
                item["schema_changed"],
                item["target_id"] == edited || item["target_id"] == moved,
                "{item}"
            );
        }

        let session = super::mcp::initialize(&request, &tenant.api_key).await;
        let mcp = super::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_stale_relations",
            json!({}),
        )
        .await;
        assert_eq!(super::mcp::tool_result_json(&mcp), report);

        assert_type_filter(&request, &auth).await;
        assert_reasons_hidden(&request, &ctx, &tenant).await;
    })
    .await;
}

/// A version row written over after a snapshot no longer holds what the relation saw.
#[tokio::test]
async fn stale_report_does_not_compare_an_overwritten_version() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let versioning = format!("/api/workspaces/{}/versioning", tenant.workspace_id);
        let set_versioning = async |state: &str| {
            request
                .put(&versioning)
                .add_header("Authorization", &auth)
                .json(&json!({"versioning": state}))
                .await
                .assert_status_ok();
        };
        set_versioning("enabled").await;
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let note = |title: &str| json!({"entity_type": "note", "data": {"title": title}});
        let source = create_note(&request, &auth, note("source")).await["entity_id"].clone();
        let target = create_note(&request, &auth, note("before")).await["entity_id"].clone();
        create_relation(&request, &auth, &source, &target).await;

        tokio::time::sleep(Duration::from_millis(2)).await;
        // The first write replaces version 1 in place, and the second leaves it behind as history.
        for state in ["suspended", "enabled"] {
            set_versioning(state).await;
            request
                .put(&format!("/api/entities/{}", target.as_str().unwrap()))
                .add_header("Authorization", &auth)
                .json(&json!({"data": {"title": "after"}}))
                .await
                .assert_status_ok();
        }

        let report = request
            .get("/api/relations/stale")
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(report["total"], 1);
        assert_eq!(report["items"][0]["reason"], "history_unavailable");
    })
    .await;
}

/// A snapshot with no recorded time is not dated by another relation holding the same version.
#[tokio::test]
async fn stale_report_does_not_date_a_snapshot_by_its_neighbour() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use yorishiro::models::_entities::entity_relations;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .put(&format!(
                "/api/workspaces/{}/versioning",
                tenant.workspace_id
            ))
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let note = |title: &str| json!({"entity_type": "note", "data": {"title": title}});
        let target = create_note(&request, &auth, note("before")).await["entity_id"].clone();
        let mut relations = Vec::new();
        for title in ["first", "second"] {
            let source = create_note(&request, &auth, note(title)).await["entity_id"].clone();
            relations.push(create_relation(&request, &auth, &source, &target).await);
        }
        // Direct write: only an import leaves a snapshot without its time.
        let mut row: entity_relations::ActiveModel =
            entity_relations::Entity::find_by_id(fixtures::uuid(&relations[0]["relation_id"]))
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .into();
        row.referenced_at = Set(None);
        row.update(&ctx.db).await.unwrap();

        tokio::time::sleep(Duration::from_millis(2)).await;
        request
            .put(&format!("/api/entities/{}", target.as_str().unwrap()))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "after"}}))
            .await
            .assert_status_ok();

        let report = request
            .get("/api/relations/stale")
            .add_header("Authorization", &auth)
            .await
            .json::<Value>();
        assert_eq!(
            report["by_reason"],
            json!([{"reason": "history_unavailable", "count": 2}])
        );
    })
    .await;
}

/// Writes the rows directly: only background jobs move an entity to another schema version.
async fn move_to_schema_version_2(ctx: &loco_rs::app::AppContext, ids: &[&Value]) {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use yorishiro::models::entity_entities;

    for id in ids {
        let mut row: entity_entities::ActiveModel =
            entity_entities::Entity::find_by_id(fixtures::uuid(id))
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .into();
        row.schema_version = Set(2);
        row.update(&ctx.db).await.unwrap();
    }
}

/// Listing relations does not disclose what their targets' history holds.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn assert_reasons_hidden(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
    tenant: &TestTenant,
) {
    let auth = format!("Bearer {}", tenant.api_key);
    let lister = fixtures::create_member(request, ctx, tenant.tenant_id, "lister").await;
    let policy = fixtures::create_policy(
        request,
        &auth,
        "list-relations",
        &fixtures::policy_document(
            "Allow",
            &[
                &Action::ListRelations.qualified(),
                &Action::GetWorkspace.qualified(),
            ],
            &["*".to_owned()],
        ),
    )
    .await;
    request
        .put(&format!("/api/users/{}/policies/{policy}", lister.id))
        .add_header("Authorization", &auth)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    for key in [
        fixtures::issue_access_key(ctx, tenant.workspace_id, lister.id).await,
        fixtures::issue_tenant_key(ctx, tenant.tenant_id, lister.id).await,
    ] {
        let response = request
            .get("/api/relations/stale")
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        response.assert_status_ok();
        let report = response.json::<Value>();
        assert_eq!(report["total"], 4);
        assert_eq!(report["by_reason"], json!([]));
        assert_eq!(report["changes"], json!([]));
        assert_eq!(report["items"][0]["reason"], Value::Null);
        assert_eq!(report["items"][0]["changed_fields"], json!([]));
    }
}

/// One relation type narrows the whole report, totals and changes included.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn assert_type_filter(request: &loco_rs::TestServer, auth: &str) {
    for (filter, total) in [("references", 4_usize), ("absent", 0)] {
        let filtered = request
            .get("/api/relations/stale")
            .add_query_param("relation_type", filter)
            .add_header("Authorization", auth)
            .await
            .json::<Value>();
        assert_eq!(filtered["total"], total, "{filter}");
        assert_eq!(filtered["items"].as_array().map(Vec::len), Some(total));
        assert_eq!(filtered["changes"] == json!([]), total == 0);
    }
}

#[tokio::test]
async fn a_relation_type_dropped_by_the_active_version_is_refused_for_older_entities() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let mut schema = fixtures::general_notes();
        fixtures::create_schema(&request, &auth, &schema).await;
        let note = |title: &str| json!({"entity_type": "note", "data": {"title": title}});
        let source = create_note(&request, &auth, note("source")).await;
        let target = create_note(&request, &auth, note("target")).await;
        schema["relation_types"] = json!({});
        fixtures::create_schema(&request, &auth, &schema).await;

        let response = request
            .post("/api/relations")
            .add_header("Authorization", &auth)
            .json(&json!({
                "source_id": source["entity_id"],
                "target_id": target["entity_id"],
                "relation_type": "references"
            }))
            .await;
        response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            response.text().contains("active schema version 2"),
            "{}",
            response.text()
        );
        let listed = request
            .get("/api/relations")
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(listed.json::<Vec<Value>>(), Vec::<Value>::new());
    })
    .await;
}
