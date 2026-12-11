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
            .json(&serde_json::json!({"name":format!("fenced-{}",uuid::Uuid::new_v4()),"definition":note_definition()})).await;
        created.assert_status(StatusCode::CREATED);
        let id = created.json::<serde_json::Value>()["template_id"].as_str().unwrap().parse().unwrap();
        let administrator = fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let key = fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await.unwrap();
        let actor = access_keys::AuthContext { access_key_id:key.id, workspace_id:None,
            tenant_id:tenant.tenant_id, user_id:Some(administrator), };
        template_templates::update_as(&ctx.db, &actor, id, UpdateTemplateInput {
            name: None, description: NullableUpdate::Replace(Some("before-revocation".into())), definition: None, tags: None, locale: NullableUpdate::Keep,
        }).await.unwrap();
        let input = || UpdateTemplateInput { name:None,description:NullableUpdate::Replace(Some("must-not-save".into())),definition:None,tags:None,locale:NullableUpdate::Keep };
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
                "name": "library-note",
                "definition": note_definition(),
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
async fn creating_forking_or_renaming_onto_a_taken_template_name_conflicts() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let auth = format!("Bearer {key}");
        let name = format!("taken-{}", uuid::Uuid::new_v4());
        let create = || async {
            request
                .post("/api/template-library")
                .add_header("Authorization", &auth)
                .json(&serde_json::json!({"name":name,"definition":note_definition()}))
                .await
        };
        let created = create().await;
        created.assert_status(StatusCode::CREATED);
        let id = created.json::<serde_json::Value>()["template_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let message = format!("a template named '{name}' already exists for this tenant");

        let duplicate = create().await;
        duplicate.assert_status(StatusCode::CONFLICT);
        assert!(duplicate.text().contains(&message), "{}", duplicate.text());

        let fork = request
            .post(&format!("/api/template-library/{id}/fork"))
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"name":name}))
            .await;
        fork.assert_status(StatusCode::CONFLICT);
        assert!(fork.text().contains(&message), "{}", fork.text());

        let other = request
            .post("/api/template-library")
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"name":"other","definition":note_definition()}))
            .await;
        other.assert_status(StatusCode::CREATED);
        let other = other.json::<serde_json::Value>();
        let other_id = other["template_id"].as_str().unwrap();
        let path = format!("/api/template-library/{other_id}");
        let renamed = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&serde_json::json!({"name":name}))
            .await;
        renamed.assert_status(StatusCode::CONFLICT);
        assert!(renamed.text().contains(&message), "{}", renamed.text());
        let saved = request.get(&path).add_header("Authorization", &auth).await;
        saved.assert_status_ok();
        assert_eq!(saved.json::<serde_json::Value>()["name"], "other");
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
            .json(&serde_json::json!({"name":"orphan","definition":note_definition()}))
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
            .find(|template| template["name"] == "general-notes")
            .expect("the official general-notes template is listed");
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
