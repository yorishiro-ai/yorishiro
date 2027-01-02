use crate::requests::fixtures::{self, TenantArgs, TestTenant};
use crate::requests::{boot_request, boot_request_with, unlicensed};
use axum::http::StatusCode;
use std::collections::BTreeMap;
use yorishiro::App;
mod mcp;

fn note_definition() -> serde_json::Value {
    fixtures::note_schema("library-note", false)
}

#[tokio::test]
async fn template_update_rejects_a_revoked_previously_authenticated_actor() {
    use yorishiro::dtos::common::NullableUpdate;
    use yorishiro::models::access_keys;
    use yorishiro::models::template_templates::{self, UpdateTemplateInput};
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let created = request.post("/api/template-library")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"title":format!("fenced-{}",uuid::Uuid::new_v4()),"definition":note_definition()})).await;
        created.assert_status(StatusCode::CREATED);
        let id = fixtures::uuid(&created.json::<serde_json::Value>()["template_id"]);
        let administrator = fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let key = fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await.unwrap();
        let actor = access_keys::AuthContext { access_key_id:key.id, workspace_id:None,
            tenant_id:tenant.tenant_id, user_id:Some(administrator), };
        template_templates::update_as(&ctx, &actor, id, UpdateTemplateInput {
            title: None, description: NullableUpdate::Replace(Some("before-revocation".into())), definition: None, categories: None, listing_description: NullableUpdate::Keep, listing_tags: None, resource_tags: BTreeMap::new(), locale: NullableUpdate::Keep,
        }).await.unwrap();
        let input = || UpdateTemplateInput { title:None,description:NullableUpdate::Replace(Some("must-not-save".into())),definition:None,categories:None,listing_description:NullableUpdate::Keep,listing_tags:None,resource_tags:BTreeMap::new(),locale:NullableUpdate::Keep };
        fixtures::revoke_key(&ctx, key.id).await;
        assert!(matches!(template_templates::update_as(&ctx, &actor, id, input()).await,
            Err(yorishiro::YorishiroError::Unauthenticated)));
        let stored = template_templates::get_template(&ctx.db, tenant.tenant_id, None, id).await.unwrap();
        assert_eq!(stored.description.as_deref(), Some("before-revocation"));
    }).await;
}

#[tokio::test]
async fn member_role_cannot_manage_the_template_library() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let member_key = fixtures::issue_member_key(&request, &ctx, tenant.tenant_id).await;

        let response = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {member_key}"))
            .json(&serde_json::json!({
                "title": "library-note",
                "definition": note_definition(),
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
async fn template_titles_can_repeat_and_forks_do_not_copy_resource_tags() {
    boot_request::<App, _, _>(|request, ctx| async move {
        use serde_json::{Value, json};

        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let create = || async {
            let response = request
                .post("/api/template-library")
                .add_header("Authorization", &auth)
                .json(&json!({"title":"repeated", "definition":note_definition(),
                    "categories":["notes"], "resource_tags":{"Name":"private", "team":"ops"}}))
                .await;
            response.assert_status(StatusCode::CREATED);
            response.json::<Value>()
        };
        let original = create().await;
        let duplicate = create().await;
        assert_ne!(original["template_id"], duplicate["template_id"]);
        assert_eq!(
            original["resource_tags"],
            json!({"Name":"private", "team":"ops"})
        );
        let id = original["template_id"].as_str().unwrap();
        assert_eq!(id.parse::<uuid::Uuid>().unwrap().get_version_num(), 4);
        let path = format!("/api/template-library/{id}");
        let updated = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"title":"repeated", "resource_tags":{"Name":null,"Team":"dev"}}))
            .await;
        updated.assert_status_ok();
        let updated = updated.json::<Value>();
        assert_eq!(updated["template_id"], original["template_id"]);
        assert_eq!(updated["resource_tags"], json!({"team":"ops","Team":"dev"}));
        let fork = request
            .post(&format!("{path}/fork"))
            .add_header("Authorization", &auth)
            .json(&json!({"title":"repeated"}))
            .await;
        fork.assert_status(StatusCode::CREATED);
        let fork = fork.json::<Value>();
        assert_ne!(fork["template_id"], original["template_id"]);
        assert_eq!(fork["fork_of"], original["template_id"]);
        assert_eq!(fork["categories"], json!(["notes"]));
        assert_eq!(fork["resource_tags"], json!({}));
    })
    .await;
}

/// Only a unique violation is a conflict: any other failed insert stays an internal error.
#[tokio::test]
async fn a_non_unique_insert_failure_is_internal_not_a_conflict() {
    use sea_orm::{ConnectionTrait, DbBackend};
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        // Direct write (c): the insert has to fail for a reason other than a unique violation, which no valid request can cause, so the target table is dropped.
        let mut drop = sea_orm::sea_query::Table::drop();
        drop.table(sea_orm::sea_query::Alias::new("template_templates"));
        if ctx.db.get_database_backend() == DbBackend::Postgres {
            drop.cascade();
        }
        ctx.db.execute(&drop).await.unwrap();
        let response = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&serde_json::json!({"title":"orphan","definition":note_definition()}))
            .await;
        response.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !response.text().contains("already exists"),
            "{}",
            response.text()
        );
    })
    .await;
}

/// The official templates are in every deployment's library from the first start, so a tenant can list one and create a schema from it.
#[tokio::test]
async fn official_templates_are_listed_and_usable_from_the_start() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let listed = request
            .get("/api/template-library")
            .add_header("Authorization", &auth)
            .await;
        listed.assert_status_ok();
        let listed = listed.json::<Vec<serde_json::Value>>();
        let official = listed
            .iter()
            .find(|template| template["title"] == "general-notes")
            .expect("the official general-notes template is listed");
        assert_eq!(
            official["template_id"],
            "22374310-21f5-4437-b28e-24b9763bcd19"
        );
        assert_eq!(official["author"], "Yorishiro");
        assert_eq!(official["visibility"], "community");

        let created = fixtures::create_schema(
            &request,
            &auth,
            &serde_json::json!({"template_id": official["template_id"]}),
        )
        .await;
        assert_eq!(created["schema"]["name"], "general-notes");
        assert_eq!(
            created["schema"]["origin_template_id"],
            official["template_id"]
        );
    })
    .await;
}

#[tokio::test]
async fn other_tenants_community_templates_are_hidden_without_a_licence() {
    boot_request_with::<App, _, _>(&[unlicensed()], |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let foreign = fixtures::foreign_community_template(&ctx).await;
        fixtures::assert_template_shared(&request, &tenant.api_key, foreign, false).await;
    })
    .await;
}

#[tokio::test]
async fn an_archived_memory_card_is_left_out_of_an_ordinary_search() {
    boot_request::<App, _, _>(|request, ctx| async move {
        use serde_json::{Value, json};

        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let workspace = tenant.workspace_id.to_string();
        fixtures::create_schema(
            &request,
            &auth,
            &serde_json::from_str::<Value>(include_str!("../../src/templates/agent-memory.json"))
                .unwrap(),
        )
        .await;
        for data in [
            json!({"title":"kept", "body":"lesson", "status":"active"}),
            json!({"title":"retired", "body":"lesson", "status":"archived"}),
        ] {
            fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type":"memory_card", "data":data}),
            )
            .await;
        }
        let found = request
            .get("/api/search?query_text=lesson&mode=keyword&entity_type=memory_card")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", workspace)
            .await;
        found.assert_status_ok();
        let found = found.json::<Value>().to_string();
        assert!(found.contains("\"kept\""), "{found}");
        assert!(!found.contains("\"retired\""), "{found}");
    })
    .await;
}

/// Each record type of the observation template meets what it is for through the ordinary write, relation and inbox calls.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one schema created from the template serves every record type"
)]
async fn the_observation_records_template_keeps_unsettled_things_visible() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let listed = request
            .get("/api/template-library")
            .add_header("Authorization", &auth)
            .await
            .json::<Vec<Value>>();
        let template = listed
            .iter()
            .find(|template| template["title"] == "observation-records")
            .expect("the observation-records template is listed");
        fixtures::create_schema(
            &request,
            &auth,
            &json!({"template_id": template["template_id"]}),
        )
        .await;
        let create = async |entity_type: &str, data: Value| {
            let created = fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type": entity_type, "data": data}),
            )
            .await;
            created["entity_id"].as_str().unwrap().to_owned()
        };
        let refused = async |entity_type: &str, data: Value| {
            request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type": entity_type, "data": data}))
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        };
        let observe = async |query: Value| {
            let response = request
                .post(&format!(
                    "/api/workspaces/{}/inbox/observe",
                    tenant.workspace_id
                ))
                .add_header("Authorization", &auth)
                .json(&query)
                .await;
            response.assert_status_ok();
            response.json::<Value>()
        };

        // A reason placed beforehand is due for promotion on its second occasion; one found afterwards never is.
        let missed = |reason: &str, stated: &str| json!({"reason": reason, "stated": stated, "occasion": "a meeting", "status": "open"});
        let first = create("missed_reason", missed("too fast", "before")).await;
        create("missed_reason", missed("too fast", "after")).await;
        create("missed_reason", missed("too loud", "before")).await;
        let reasons = json!({
            "scope": {"entity_type": "missed_reason", "status_field": "status",
                "category_field": "reason", "filter": {"stated": "before"},
                "dispositions": {"promoted": "decided"}},
            "limits": {"items": 2}
        });
        assert_eq!(observe(reasons.clone()).await["escalated"], json!([]));
        let second = create("missed_reason", missed("too fast", "before")).await;
        let mut due: Vec<String> = observe(reasons).await["escalated"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["item_id"].as_str().unwrap().to_owned())
            .collect();
        due.sort_unstable();
        let mut expected = [first, second];
        expected.sort_unstable();
        assert_eq!(due, expected);

        // The two directions are counted apart and an unread stretch is not nothing new.
        for direction in ["yes", "yes", "no"] {
            create("passage", json!({"what": "a proposal", "direction": direction, "status": "unjudged"})).await;
        }
        let passages = observe(json!({"scope": {"entity_type": "passage", "status_field": "status",
            "category_field": "direction", "dispositions": {"judged": "decided", "uncounted": "closed"}}}))
        .await;
        assert_eq!(passages["by_category"]["yes"]["undecided"], 2);
        assert_eq!(passages["by_category"]["no"]["undecided"], 1);
        refused("read_interval", json!({"from": "10", "until": "20", "status": "unread"})).await;
        create("read_interval", json!({"from": "1", "until": "9", "status": "read"})).await;
        create("read_interval", json!({"from": "10", "until": "20", "status": "unread", "reason": "skipped"})).await;
        let intervals = observe(json!({"scope": {"entity_type": "read_interval", "status_field": "status",
            "category_field": "status", "dispositions": {"read": "decided"}}}))
        .await;
        assert_eq!(intervals["by_category"]["unread"]["undecided"], 1);
        assert_eq!(intervals["by_category"]["read"]["undecided"], 0);

        // An unobserved patrol says why, and a received signal says when.
        refused("poll", json!({"polled_at": "2027-01-01T00:00:00Z", "status": "unobserved"})).await;
        let deadline = |status: &str| json!({"what": "report", "kind": "external_deadline",
            "due": "2027-01-01", "recipient": "reviewer", "status": status});
        refused("deadline", deadline("received")).await;
        create("deadline", deadline("pending")).await;
        refused("doubt", json!({"content": "stale", "dropped_if": "it updates"})).await;

        // A lapsed permission comes back to whoever granted it.
        create("permission", json!({"what": "post", "strength": "weak", "granted_by": "owner",
            "lapses_when": "a month passes", "after_lapse": "ask", "review_on": "2027-01-01",
            "status": "lapsed"}))
        .await;
        let permissions = observe(json!({"scope": {"entity_type": "permission", "status_field": "status",
            "due_field": "review_on", "addressee_field": "granted_by", "as_of": "2027-01-02",
            "dispositions": {"renewed": "decided", "ended": "closed"}}}))
        .await;
        assert_eq!(permissions["attention"]["due"].as_array().unwrap().len(), 1);
        assert_eq!(permissions["attention"]["by_addressee"]["owner"]["count"], 1);

        // A move between kinds keeps the original words and stays traceable, with the way it was checked.
        let before = create("statement", json!({"wording": "I like mornings", "kind": "preference"})).await;
        let after = create("statement", json!({"wording": "I like mornings", "kind": "promise",
            "moved_on": "2027-01-01", "how_confirmed": "asked again"}))
        .await;
        request
            .post("/api/relations")
            .add_header("Authorization", &auth)
            .json(&json!({"relation_type": "became", "source_id": before, "target_id": after}))
            .await
            .assert_status(StatusCode::CREATED);
    })
    .await;
}

/// A PATCH that changes nothing must not read a template the caller does not own.
#[tokio::test]
async fn an_empty_update_returns_only_an_owned_template() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let official = yorishiro::models::template_templates::seed_official_library(&ctx.db)
            .await
            .unwrap()[0]
            .id;
        request
            .patch(&format!("/api/template-library/{official}"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({}))
            .await
            .assert_status(StatusCode::NOT_FOUND);

        let created = request
            .post("/api/template-library")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"title":"mine","definition":note_definition()}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let id = created.json::<serde_json::Value>()["template_id"].clone();
        let response = request
            .patch(&format!("/api/template-library/{}", id.as_str().unwrap()))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({}))
            .await;
        response.assert_status_ok();
        assert_eq!(response.json::<serde_json::Value>()["title"], "mine");
    })
    .await;
}
