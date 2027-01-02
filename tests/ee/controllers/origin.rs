use crate::requests::boot_request;
use crate::requests::fixtures::TestTenant;
use axum::http::StatusCode;
use sea_orm::TransactionTrait;
use serde_json::json;
use uuid::Uuid;
use yorishiro::App;
mod mcp;

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn create_template(
    request: &loco_rs::TestServer,
    key: &str,
    definition: serde_json::Value,
) -> Uuid {
    let response = request
        .post("/api/template-library")
        .add_header("Authorization", format!("Bearer {key}"))
        .json(&json!({ "title": "library-note", "definition": definition }))
        .await;
    response.assert_status(StatusCode::CREATED);
    serde_json::from_value(response.json::<serde_json::Value>()["template_id"].clone())
        .expect("created template ID")
}

fn note_definition() -> serde_json::Value {
    crate::requests::fixtures::note_schema("library-note", false)
}

/// Waits until a request is queued on the PostgreSQL advisory lock `key`.
///
/// Observes `pg_locks`, so the ordering is the real lock wait rather than a fixed delay.
async fn wait_for_advisory_lock(ctx: &loco_rs::app::AppContext, key: &str) {
    use sea_orm::{FromQueryResult, Statement};
    #[derive(FromQueryResult)]
    struct LockWait {
        waiting: bool,
    }
    let key = key.to_owned();
    crate::requests::jobs::wait_until(
        "request waits on the target advisory lock",
        std::time::Duration::from_secs(10),
        || {
            let db = ctx.db.clone();
            let key = key.clone();
            async move {
                let waiting = LockWait::find_by_statement(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND classid::bigint = ((hashtextextended($1, 0) >> 32) & 4294967295) AND objid::bigint = (hashtextextended($1, 0) & 4294967295) AND objsubid = 1) AS waiting",
                    [key.into()],
                ))
                .one(&db)
                .await
                .expect("observe revision lock wait")
                .expect("lock observation")
                .waiting;
                waiting.then_some(())
            }
        },
    )
    .await;
}

#[tokio::test]
async fn a_relation_only_template_revision_stays_pending_after_merge_is_refused() {
    use serde_json::Value;

    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::new(&request, &ctx).await;
        let LinkedTopicSchema {
            auth,
            library_key,
            mut definition,
            template,
            schema,
        } = linked_topic_schema(&request, &ctx, &setup).await;
        add_about_relation(&request, &library_key, &template, &mut definition).await;
        for _ in 0..2 {
            let preview = request
                .get(&format!("/api/schemas/{schema}/versions/1/merge-preview"))
                .add_header("Authorization", &auth)
                .await;
            preview.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
            assert!(preview.text().contains("changes relation types"));
            request
                .post(&format!("/api/schemas/{schema}/versions/1/merge"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let active = request
            .get("/api/schemas/active")
            .add_header("Authorization", &auth)
            .await;
        active.assert_status_ok();
        assert_eq!(active.json::<Value>()["schema_id"], schema);
        let pending = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", &auth)
            .await;
        pending.assert_status_ok();
        let pending_body = pending.json::<Vec<Value>>();
        assert_eq!(pending_body.len(), 1);
        assert!(
            pending_body[0]["blocked"]
                .as_str()
                .is_some_and(|reason| reason.contains("changes relation types")),
            "the listing must say why following is refused: {pending_body:?}"
        );
    })
    .await;
}

/// Accepting the upstream definition writes it as the next version even when relation types changed, discarding local edits.
#[tokio::test]
async fn accepting_upstream_writes_the_template_definition_over_local_edits() {
    use serde_json::Value;

    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::new(&request, &ctx).await;
        let LinkedTopicSchema {
            auth,
            library_key,
            mut definition,
            template,
            schema,
        } = linked_topic_schema(&request, &ctx, &setup).await;

        // The workspace adds a field of its own.
        let mut local = definition.clone();
        local["entity_types"]["note"]["fields"]["local_only"] = json!({"type": "string"});
        crate::requests::fixtures::create_schema(&request, &auth, &local).await;

        // The template revision changes relation types.
        add_about_relation(&request, &library_key, &template, &mut definition).await;

        // A merge refuses the relation-type change...
        request
            .post(&format!("/api/schemas/{schema}/versions/2/merge"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // ...while accepting upstream writes the template definition as version 3.
        let accepted = request
            .post(&format!(
                "/api/schemas/{schema}/versions/2/merge?strategy=accept_upstream"
            ))
            .add_header("Authorization", &auth)
            .await;
        accepted.assert_status(StatusCode::CREATED);
        let body: Value = accepted.json();
        assert_eq!(body["schema"]["version"], 3);
        let accepted_definition: yorishiro::models::schema_schemas::metaschema::MetaSchemaDefinition =
            serde_json::from_value(body["schema"]["definition"].clone()).expect("accepted definition");
        let template_definition: yorishiro::models::schema_schemas::metaschema::MetaSchemaDefinition =
            serde_json::from_value(definition.clone()).expect("template definition");
        assert_eq!(
            accepted_definition.relation_types,
            template_definition.relation_types
        );
        assert!(
            body["schema"]["definition"]["entity_types"]["note"]["fields"]
                .get("local_only")
                .is_none(),
            "accepting upstream discards local edits: {}",
            body["schema"]["definition"]
        );
        assert_eq!(body["summary"]["has_conflicts"], false);
    })
    .await;
}

/// A schema with no origin template reports nothing to follow, and merge-preview/merge both refuse it: the whole point of the origin/merge chain only applies to a schema copied from a template.
#[tokio::test]
async fn a_schema_with_no_origin_is_never_reported_or_mergeable() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::new(&request, &ctx).await;

        let create = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&note_definition())
            .await;
        assert_eq!(
            create.status_code(),
            StatusCode::CREATED,
            "response: {:?}",
            create.text()
        );
        let schema_id: Uuid = crate::requests::fixtures::uuid(&create.json::<serde_json::Value>()["schema"]["schema_id"]);

        let changes = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(changes.status_code(), StatusCode::OK);
        assert!(
            changes.json::<Vec<serde_json::Value>>().is_empty(),
            "a schema with no origin template must never be reported"
        );

        let preview = request
            .get(&format!("/api/schemas/{schema_id}/versions/1/merge-preview"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            preview.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "response: {:?}",
            preview.text()
        );
        let body: serde_json::Value = preview.json();
        assert_eq!(body["error"]["code"], "validation_failed");
        assert_eq!(
            body["error"]["message"],
            format!("schema '{schema_id}' does not follow a template")
        );
        assert_eq!(
            body["error"]["hint"],
            "only a schema created from a template library entry can be merged; create one with POST /api/schemas and a template_id"
        );
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one origin history tracks local edits across upstream publication, merge preview, merge, and acknowledgement"
)]
async fn upstream_changes_preview_and_merge_round_trip() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::new(&request, &ctx).await;
        let library_key = crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id).await;
        let template = create_template(&request, &library_key, note_definition()).await;

        let create = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&json!({ "template_id": template.to_string() }))
            .await;
        assert_eq!(
            create.status_code(),
            StatusCode::CREATED,
            "response: {:?}",
            create.text()
        );

        let before = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(before.json::<Vec<serde_json::Value>>(), [] as [serde_json::Value; 0]);

        let local_definition = json!({
                "name": "library-note",
                "entity_types": {
                    "note": {
                        "fields": {
                            "title": { "type": "string", "required": true },
                            "internal_ref": { "type": "string" }
                        }
                    }
                }
            });
        let edit_local = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&local_definition)
            .await;
        assert_eq!(
            edit_local.status_code(),
            201,
            "response: {:?}",
            edit_local.text()
        );
        let updated_definition: yorishiro::models::schema_schemas::metaschema::MetaSchemaDefinition =
            serde_json::from_value(serde_json::json!({
            "name": "library-note",
            "entity_types": {
                "note": {
                    "fields": {
                        "title": { "type": "string", "required": true },
                        "category": { "type": "string" }
                    }
                }
            }
            }))
            .expect("parse updated definition");
        for _ in 0..2 {
            request
                .patch(&format!("/api/template-library/{template}"))
                .add_header("Authorization", format!("Bearer {library_key}"))
                .json(&json!({ "definition": updated_definition }))
                .await
                .assert_status(StatusCode::OK);
        }

        let local_after_publication = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&local_definition)
            .await;
        assert_eq!(
            local_after_publication.status_code(),
            201,
            "response: {:?}",
            local_after_publication.text()
        );
        let schema_id: Uuid = crate::requests::fixtures::uuid(&local_after_publication.json::<serde_json::Value>()["schema"]["schema_id"]);

        let after = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let after_body: Vec<serde_json::Value> = after.json();
        assert_eq!(
            after_body.len(),
            1,
            "the edited template must now be reported: {after_body:?}"
        );
        assert_eq!(after_body[0]["schema_id"], schema_id.to_string());
        assert_eq!(after_body[0]["blocked"], serde_json::Value::Null);
        assert_eq!(after_body[0]["summary"]["total_fields"], 2);
        assert_eq!(after_body[0]["summary"]["auto_add"], 1);
        assert_eq!(after_body[0]["summary"]["keep_local"], 1);

        let preview = request
            .get(&format!("/api/schemas/{schema_id}/versions/3/merge-preview"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            preview.status_code(),
            StatusCode::OK,
            "response: {:?}",
            preview.text()
        );
        let plan: serde_json::Value = preview.json();
        let fields = plan["fields"].as_array().unwrap();
        assert!(
            fields
                .iter()
                .any(|f| f["field"] == "category" && f["verdict"] == "auto_add"),
            "upstream's addition must be in the plan: {fields:?}"
        );
        assert_eq!(plan["summary"]["total_fields"], 2);
        assert_eq!(plan["summary"]["auto_add"], 1);
        assert_eq!(plan["summary"]["keep_local"], 1);
        assert!(
            fields
                .iter()
                .any(|f| f["field"] == "internal_ref" && f["verdict"] == "keep_local"),
            "the workspace's own field is reported as kept, not silently dropped: {fields:?}"
        );

        let merge = request
            .post(&format!("/api/schemas/{schema_id}/versions/3/merge"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            merge.status_code(),
            StatusCode::CREATED,
            "response: {:?}",
            merge.text()
        );
        let merge_body: serde_json::Value = merge.json();
        let merged_fields = &merge_body["schema"]["definition"]["entity_types"]["note"]["fields"];
        assert!(
            merged_fields.get("category").is_some(),
            "upstream's addition must land: {merged_fields:?}"
        );
        assert!(
            merged_fields.get("internal_ref").is_some(),
            "the workspace's own field must survive: {merged_fields:?}"
        );
        assert_eq!(merge_body["schema"]["version"], 4);
        assert_eq!(merge_body["summary"]["total_fields"], 2);
        assert_eq!(merge_body["summary"]["has_conflicts"], false);

        request
            .patch(&format!("/api/template-library/{template}"))
            .add_header("Authorization", format!("Bearer {library_key}"))
            .json(&json!({ "definition": updated_definition }))
            .await
            .assert_status_ok();

        let acknowledged = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(acknowledged.json::<Vec<serde_json::Value>>(), [] as [serde_json::Value; 0]);
    })
    .await;
}

/// A publication racing with merge cannot be acknowledged by the merge that read the older revision.
#[tokio::test]
async fn publication_waits_for_merge_revision_lock_and_remains_pending() {
    // SQLite has no advisory lock to block publication behind the merge revision lock.
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let request = std::sync::Arc::new(request);
        let setup = TestTenant::new(&request, &ctx).await;
        let library_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id)
                .await;
        let template = create_template(&request, &library_key, note_definition()).await;
        let create = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&json!({ "template_id": template.to_string() }))
            .await;
        assert_eq!(create.status_code(), StatusCode::CREATED);
        let schema_id: Uuid = crate::requests::fixtures::uuid(
            &create.json::<serde_json::Value>()["schema"]["schema_id"],
        );

        request
            .patch(&format!("/api/template-library/{template}"))
            .add_header("Authorization", format!("Bearer {library_key}"))
            .json(&json!({ "definition": {
                "name": "library-note",
                "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "category": { "type": "string" }
                } } }
            } }))
            .await
            .assert_status(StatusCode::OK);

        // Hold only this workspace's schema lock so merge stops after taking the origin lock.
        let blocker = ctx.db.begin().await.expect("begin schema lock blocker");
        yorishiro::models::schema_schemas::lock_version(&blocker, setup.workspace_id)
            .await
            .expect("hold schema version lock");
        let merge_request = request.clone();
        let merge_key = setup.api_key.clone();
        let merge = async move {
            merge_request
                .post(&format!("/api/schemas/{schema_id}/versions/1/merge"))
                .add_header("Authorization", format!("Bearer {merge_key}"))
                .await
        };

        let publish_after_merge_waits = async {
            wait_for_advisory_lock(&ctx, &format!("{}:schema", setup.workspace_id)).await;
            let update_request = request.clone();
            let update_key = library_key.clone();
            let update = async move {
                update_request
                    .patch(&format!("/api/template-library/{template}"))
                    .add_header("Authorization", format!("Bearer {update_key}"))
                    .json(&json!({ "definition": {
                    "name": "library-note",
                    "entity_types": { "note": { "fields": {
                        "title": { "type": "string", "required": true },
                        "category": { "type": "string" },
                        "status": { "type": "string" }
                    } } }
                } }))
                    .await
            };
            let release = async {
                // IAM serializes same-tenant publication before it reaches the origin lock.
                wait_for_advisory_lock(&ctx, &format!("tenant-membership:{}", setup.tenant_id))
                    .await;
                blocker.rollback().await.expect("release schema lock");
            };
            let (published, ()) = tokio::join!(update, release);
            published.assert_status(StatusCode::OK);
        };
        let (merged, ()) = tokio::join!(merge, publish_after_merge_waits);
        merged.assert_status(StatusCode::CREATED);
        assert_eq!(merged.json::<serde_json::Value>()["schema"]["version"], 2);

        let changes = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let body: Vec<serde_json::Value> = changes.json();
        assert_eq!(body.len(), 1);
        assert_eq!(body[0]["summary"]["auto_add"], 1);
    })
    .await;
}

/// Merging a schema whose two sides conflict on the same field is refused rather than picking one side silently.
#[tokio::test]
async fn merging_a_conflicting_field_is_refused() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::new(&request, &ctx).await;
        let base_def = json!({
            "name": "library-note",
            "entity_types": {
                "note": { "fields": { "priority": { "type": "string" } } }
            }
        });
        let library_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id)
                .await;
        let template = create_template(&request, &library_key, base_def.clone()).await;

        crate::requests::fixtures::create_schema(
            &request,
            &format!("Bearer {}", setup.api_key),
            &json!({ "template_id": template.to_string() }),
        )
        .await;

        let local = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&json!({
                "name": "library-note",
                "entity_types": {
                    "note": { "fields": { "priority": { "type": "boolean" } } }
                }
            }))
            .await;
        local.assert_status(StatusCode::CREATED);
        let schema_id: Uuid = serde_json::from_value(
            local.json::<serde_json::Value>()["schema"]["schema_id"].clone(),
        )
        .expect("active local schema ID");

        request
            .patch(&format!("/api/template-library/{template}"))
            .add_header("Authorization", format!("Bearer {library_key}"))
            .json(&json!({ "definition": {
                        "name": "library-note",
                        "entity_types": {
                            "note": { "fields": { "priority": { "type": "integer" } } }
                        }
            } }))
            .await
            .assert_status(StatusCode::OK);

        let merge = request
            .post(&format!("/api/schemas/{schema_id}/versions/2/merge"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            merge.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "response: {:?}",
            merge.text()
        );
        assert!(
            merge.json::<serde_json::Value>()["error"]["message"]
                .as_str()
                .expect("merge error message")
                .contains("conflict")
        );
        let pending = request
            .get("/api/schemas/upstream-changes")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        let pending_body: Vec<serde_json::Value> = pending.json();
        assert_eq!(pending_body.len(), 1);
        assert_eq!(pending_body[0]["summary"]["conflict"], 1);
    })
    .await;
}

/// A merge that read version 1 refuses once version 2 is created while it waits for the origin lock.
#[tokio::test]
async fn a_merge_refuses_when_a_newer_version_lands_while_it_waits() {
    // SQLite has no advisory lock to order the merge and the competing version.
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let request = std::sync::Arc::new(request);
        let setup = TestTenant::new(&request, &ctx).await;
        let library_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id)
                .await;
        let template = create_template(&request, &library_key, note_definition()).await;
        let create = crate::requests::fixtures::create_schema(
            &request,
            &format!("Bearer {}", setup.api_key),
            &json!({ "template_id": template.to_string() }),
        )
        .await;
        let schema_id: Uuid = crate::requests::fixtures::uuid(&create["schema"]["schema_id"]);
        request
            .patch(&format!("/api/template-library/{template}"))
            .add_header("Authorization", format!("Bearer {library_key}"))
            .json(&json!({ "definition": {
                "name": "library-note",
                "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "category": { "type": "string" }
                } } }
            } }))
            .await
            .assert_status(StatusCode::OK);

        // Hold the origin lock so the merge stops after reading version 1.
        let blocker = ctx.db.begin().await.expect("begin origin lock blocker");
        yorishiro::db::lock_for_update(&blocker, &format!("template-origin:{template}"))
            .await
            .expect("hold origin lock");
        let merge_request = request.clone();
        let merge_key = setup.api_key.clone();
        let merge = async move {
            merge_request
                .post(&format!("/api/schemas/{schema_id}/versions/1/merge"))
                .add_header("Authorization", format!("Bearer {merge_key}"))
                .await
        };
        let edit_and_release = async {
            wait_for_advisory_lock(&ctx, &format!("template-origin:{template}")).await;

            // A local version lands while the merge waits.
            crate::requests::fixtures::create_schema(
                &request,
                &format!("Bearer {}", setup.api_key),
                &json!({ "name": "library-note", "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "local_only": { "type": "string" }
                } } } }),
            )
            .await;

            blocker.rollback().await.expect("release origin lock");
        };
        let (merged, ()) = tokio::join!(merge, edit_and_release);
        assert_eq!(
            merged.status_code(),
            StatusCode::CONFLICT,
            "{}",
            merged.text()
        );
    })
    .await;
}

/// A template its owner made private again is no longer reported to the tenants that copied it.
#[tokio::test]
async fn upstream_changes_hide_a_template_made_private_again() {
    // Two tenants need PostgreSQL.
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let publisher = TestTenant::new(&request, &ctx).await;
        let reader = TestTenant::new(&request, &ctx).await;
        let publisher_key = crate::requests::fixtures::issue_tenant_key(
            &ctx,
            publisher.tenant_id,
            publisher.owner_id,
        )
        .await;
        let publisher_auth = format!("Bearer {publisher_key}");
        let reader_auth = format!("Bearer {}", reader.api_key);
        let template = create_template(&request, &publisher_key, note_definition()).await;
        request
            .put(&format!("/api/marketplace/{template}/visibility"))
            .add_header("Authorization", &publisher_auth)
            .json(&json!({"visibility": "community"}))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .post(&format!("/api/marketplace/{template}/versions"))
            .add_header("Authorization", &publisher_auth)
            .json(&json!({"definition": note_definition(), "status": "stable"}))
            .await
            .assert_status(StatusCode::CREATED);
        crate::requests::fixtures::create_schema(
            &request,
            &reader_auth,
            &json!({"template_id": template.to_string()}),
        )
        .await;
        request
            .patch(&format!("/api/template-library/{template}"))
            .add_header("Authorization", &publisher_auth)
            .json(&json!({"definition": {
                "name": "library-note",
                "entity_types": {"note": {"fields": {
                    "title": {"type": "string", "required": true},
                    "category": {"type": "string"}
                }}}
            }}))
            .await
            .assert_status_ok();

        for (visibility, reported) in [("community", 1), ("tenant", 0)] {
            request
                .put(&format!("/api/marketplace/{template}/visibility"))
                .add_header("Authorization", &publisher_auth)
                .json(&json!({"visibility": visibility}))
                .await
                .assert_status(StatusCode::NO_CONTENT);
            let changes = request
                .get("/api/schemas/upstream-changes")
                .add_header("Authorization", &reader_auth)
                .await;
            assert_eq!(
                changes.json::<Vec<serde_json::Value>>().len(),
                reported,
                "{visibility}"
            );
        }
    })
    .await;
}

/// A schema linked to a library template with `note` and `topic` types.
struct LinkedTopicSchema {
    auth: String,
    library_key: String,
    definition: serde_json::Value,
    template: Uuid,
    schema: String,
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn linked_topic_schema(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
    setup: &TestTenant,
) -> LinkedTopicSchema {
    let auth = format!("Bearer {}", setup.api_key);
    let library_key =
        crate::requests::fixtures::issue_tenant_key(ctx, setup.tenant_id, setup.owner_id).await;
    let mut definition = note_definition();
    definition["entity_types"]["topic"] = definition["entity_types"]["note"].clone();
    let template = create_template(request, &library_key, definition.clone()).await;
    let schema = crate::requests::fixtures::create_schema(
        request,
        &auth,
        &serde_json::json!({"template_id": template}),
    )
    .await["schema"]["schema_id"]
        .as_str()
        .unwrap()
        .to_owned();
    LinkedTopicSchema {
        auth,
        library_key,
        definition,
        template,
        schema,
    }
}

/// Revises the template's relation types.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn add_about_relation(
    request: &loco_rs::TestServer,
    library_key: &str,
    template: &Uuid,
    definition: &mut serde_json::Value,
) {
    definition["relation_types"] =
        serde_json::json!({"about": {"source": "note", "target": "topic"}});
    request
        .patch(&format!("/api/template-library/{template}"))
        .add_header("Authorization", format!("Bearer {library_key}"))
        .json(&serde_json::json!({"definition": definition}))
        .await
        .assert_status_ok();
}
