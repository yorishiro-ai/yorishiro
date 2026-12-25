use std::collections::BTreeMap;

use crate::requests::boot_request;
use axum::http::StatusCode;
use yorishiro::App;

use crate::requests::fixtures::{self, TenantArgs, TestTenant};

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
        let id = created.json::<serde_json::Value>()["template_id"].as_str().unwrap().parse().unwrap();
        let administrator = fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let key = fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await.unwrap();
        let actor = access_keys::AuthContext { access_key_id:key.id, workspace_id:None,
            tenant_id:tenant.tenant_id, user_id:Some(administrator), };
        template_templates::update_as(&ctx.db, &actor, id, UpdateTemplateInput {
            title: None, description: NullableUpdate::Replace(Some("before-revocation".into())), definition: None, categories: None, listing_description: NullableUpdate::Keep, listing_tags: None, resource_tags: BTreeMap::new(), locale: NullableUpdate::Keep,
        }).await.unwrap();
        let input = || UpdateTemplateInput { title:None,description:NullableUpdate::Replace(Some("must-not-save".into())),definition:None,categories:None,listing_description:NullableUpdate::Keep,listing_tags:None,resource_tags:BTreeMap::new(),locale:NullableUpdate::Keep };
        fixtures::revoke_key(&ctx, key.id).await;
        assert!(matches!(template_templates::update_as(&ctx.db, &actor, id, input()).await,
            Err(yorishiro::YorishiroError::Unauthenticated)));
        let stored = template_templates::get_template(&ctx.db, tenant.tenant_id, id).await.unwrap();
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

        let created = request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"template_id": official["template_id"]}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created = created.json::<serde_json::Value>();
        assert_eq!(created["schema"]["name"], "general-notes");
        assert_eq!(
            created["schema"]["origin_template_id"],
            official["template_id"]
        );
    })
    .await;
}

#[tokio::test]
async fn seeding_drops_an_official_template_that_is_no_longer_built_in() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use yorishiro::models::template_templates::{ActiveModel, Entity, seed_official_library};

    boot_request::<App, _, _>(|_request, ctx| async move {
        let built_in = seed_official_library(&ctx.db).await.unwrap();
        let tenant_id = Entity::find_by_id(built_in[0].id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .tenant_id;
        let retired = ActiveModel {
            tenant_id: Set(tenant_id),
            title: Set("retired".into()),
            definition: Set(note_definition()),
            visibility: Set("community".into()),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();

        seed_official_library(&ctx.db).await.unwrap();

        assert!(
            Entity::find_by_id(retired.id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            Entity::find_by_id(built_in[0].id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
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
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(
                &serde_json::from_str::<Value>(include_str!(
                    "../../src/templates/agent-memory.json"
                ))
                .unwrap(),
            )
            .await
            .assert_status(StatusCode::CREATED);
        for data in [
            json!({"title":"kept", "body":"lesson", "status":"active"}),
            json!({"title":"retired", "body":"lesson", "status":"archived"}),
        ] {
            request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type":"memory_card", "data":data}))
                .await
                .assert_status(StatusCode::CREATED);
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

#[tokio::test]
async fn deleting_a_template_detaches_a_schema_that_is_still_being_created_from_it() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, DbBackend, EntityTrait, TransactionTrait};
    use yorishiro::models::_entities::schema_schemas;
    use yorishiro::models::schema_schemas::{SchemaOrigin, create_schema};
    use yorishiro::models::template_templates::{ActiveModel, Entity, seed_official_library};

    boot_request::<App, _, _>(|request, ctx| async move {
        // SQLite has one writer at a time, so the two cannot overlap there.
        if ctx.db.get_database_backend() != DbBackend::Postgres {
            return;
        }
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let built_in = seed_official_library(&ctx.db).await.unwrap();
        let official = Entity::find_by_id(built_in[0].id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let retired = ActiveModel {
            tenant_id: Set(official.tenant_id),
            title: Set("retired".into()),
            definition: Set(note_definition()),
            visibility: Set("community".into()),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        let definition: yorishiro::models::schema_schemas::metaschema::MetaSchemaDefinition =
            serde_json::from_value(note_definition()).unwrap();

        let creating = ctx.db.begin().await.unwrap();
        let (schema, _) = create_schema(
            &creating,
            tenant.tenant_id,
            tenant.workspace_id,
            definition.clone(),
            SchemaOrigin::FromTemplate {
                id: retired.id,
                snapshot: definition,
            },
        )
        .await
        .unwrap();
        let (seeded, ()) = tokio::join!(seed_official_library(&ctx.db), async {
            // Long enough for the deletion to reach the row the insert holds.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            creating.commit().await.unwrap();
        });
        seeded.unwrap();

        let stored = schema_schemas::Entity::find_by_id(schema.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.origin_template_id, None);
        assert_eq!(stored.origin_status, "detached");
    })
    .await;
}

#[tokio::test]
async fn deleting_a_template_while_its_schema_gets_a_new_version_does_not_deadlock() {
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, DbBackend, EntityTrait, QuerySelect, TransactionTrait,
    };
    use yorishiro::models::_entities::schema_schemas;
    use yorishiro::models::schema_schemas::{SchemaOrigin, create_schema};
    use yorishiro::models::template_templates::{ActiveModel, Entity, seed_official_library};

    boot_request::<App, _, _>(|request, ctx| async move {
        // SQLite has one writer at a time, so the two cannot overlap there.
        if ctx.db.get_database_backend() != DbBackend::Postgres {
            return;
        }
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let built_in = seed_official_library(&ctx.db).await.unwrap();
        let official = Entity::find_by_id(built_in[0].id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let retired = ActiveModel {
            tenant_id: Set(official.tenant_id),
            title: Set("retired".into()),
            definition: Set(note_definition()),
            visibility: Set("community".into()),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        let definition: yorishiro::models::schema_schemas::metaschema::MetaSchemaDefinition =
            serde_json::from_value(note_definition()).unwrap();
        let (first, _) = create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            definition.clone(),
            SchemaOrigin::FromTemplate {
                id: retired.id,
                snapshot: definition.clone(),
            },
        )
        .await
        .unwrap();

        let versioning = ctx.db.begin().await.unwrap();
        // A new version locks its predecessor before it references the template.
        schema_schemas::Entity::find_by_id(first.id)
            .lock_exclusive()
            .one(&versioning)
            .await
            .unwrap();
        let (seeded, second) = tokio::join!(seed_official_library(&ctx.db), async {
            // Long enough for the deletion to reach the locked schema.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let (second, _) = create_schema(
                &versioning,
                tenant.tenant_id,
                tenant.workspace_id,
                definition,
                SchemaOrigin::Inherit,
            )
            .await
            .unwrap();
            versioning.commit().await.unwrap();
            second
        });
        seeded.unwrap();

        let stored = schema_schemas::Entity::find_by_id(second.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.origin_template_id, None);
        assert_eq!(stored.origin_status, "detached");
    })
    .await;
}
