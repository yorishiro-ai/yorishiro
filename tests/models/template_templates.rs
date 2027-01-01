use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
#[cfg(feature = "enterprise")]
use serde_json::json;
#[cfg(feature = "enterprise")]
use uuid::Uuid;
use yorishiro::App;
#[cfg(feature = "enterprise")]
use yorishiro::models::template_templates as templates;

fn note_definition(name: &str) -> serde_json::Value {
    crate::requests::fixtures::note_schema(name, false)
}

#[cfg(feature = "enterprise")]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario publishes a template and checks list and get for every tenant"
)]
async fn list_and_get_respect_tenant_and_community_visibility() {
    use crate::requests::fixtures::{TenantArgs, TestTenant};
    use yorishiro::models::pagination::ListParams;

    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let owner_a = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let owner_b = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_a = owner_a.tenant_id;
        let key_a =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant_a, owner_a.owner_id).await;
        let key_b =
            crate::requests::fixtures::issue_tenant_key(&ctx, owner_b.tenant_id, owner_b.owner_id)
                .await;
        let mut ids = Vec::new();
        for (key, name) in [
            (&key_a, "a-private"),
            (&key_b, "b-community"),
            (&key_b, "b-private"),
        ] {
            let response = request
                .post("/api/template-library")
                .add_header("Authorization", format!("Bearer {key}"))
                .json(&json!({"title": name, "definition": note_definition(name)}))
                .await;
            assert_eq!(response.status_code(), 201, "{}", response.text());
            let body: serde_json::Value = response.json();
            ids.push(Uuid::parse_str(body["template_id"].as_str().unwrap()).unwrap());
        }
        let [private, community, hidden]: [Uuid; 3] = ids.try_into().unwrap();

        {
            use std::sync::Arc;
            use yorishiro::edition::ee::controllers::middleware::edition::LicenceState;
            assert!(
                ctx.shared_store
                    .get::<Arc<LicenceState>>()
                    .expect("production boot installs licence state")
                    .is_active(),
                "licensed template publication tests require an active licence"
            );
            let response = request
                .put(&format!("/api/marketplace/{community}/visibility"))
                .add_header("Authorization", format!("Bearer {key_b}"))
                .json(&json!({"visibility": "community"}))
                .await;
            assert_eq!(response.status_code(), 204, "{}", response.text());
            // Another tenant sees a community template only once a non-draft version exists.
            assert!(
                templates::get_template(&ctx.db, tenant_a, templates::shared_templates(&ctx), community)
                    .await
                    .is_err(),
                "a community template with nothing published must stay hidden"
            );
            request
                .post(&format!("/api/marketplace/{community}/versions"))
                .add_header("Authorization", format!("Bearer {key_b}"))
                .json(&json!({
                    "definition": {"name": "shared", "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}},
                    "status": "stable"
                }))
                .await
                .assert_status(axum::http::StatusCode::CREATED);
        }

        let mut visible = Vec::new();
        let mut offset = 0;
        loop {
            let page = templates::list_templates(
                &ctx.db,
                tenant_a,
                templates::shared_templates(&ctx),
                ListParams::new(Some(200), Some(offset)),
            )
            .await
            .expect("list_templates");
            let last = page.len() < 200;
            visible.extend(page.into_iter().map(|template| template.id));
            if last {
                break;
            }
            offset += 200;
        }
        assert!(visible.contains(&private), "own template must be visible");
        assert!(
            visible.contains(&community),
            "community template must be visible"
        );
        assert!(
            !visible.contains(&hidden),
            "another tenant's private template must not be visible"
        );

        templates::get_template(&ctx.db, tenant_a, templates::shared_templates(&ctx), private)
            .await
            .expect("own template is gettable");
        templates::get_template(&ctx.db, tenant_a, templates::shared_templates(&ctx), community)
            .await
            .expect("community template is gettable");
        let denied = templates::get_template(&ctx.db, tenant_a, templates::shared_templates(&ctx), hidden).await;
        assert!(
            denied.is_err(),
            "another tenant's private template must 404, got {denied:?}"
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
            definition: Set(note_definition("library-note")),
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
async fn deleting_a_template_waits_for_a_version_being_created_from_it() {
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DbBackend, EntityTrait, Statement,
        TransactionTrait,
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
            definition: Set(note_definition("library-note")),
            visibility: Set("community".into()),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        let definition: yorishiro::models::schema_schemas::metaschema::MetaSchemaDefinition =
            serde_json::from_value(note_definition("library-note")).unwrap();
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

        // The new version archives the first one, which the deletion also has to update.
        let versioning = ctx.db.begin().await.unwrap();
        let (second, _) = create_schema(
            &versioning,
            tenant.tenant_id,
            tenant.workspace_id,
            definition,
            SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let (seeded, ()) = tokio::join!(seed_official_library(&ctx.db), async {
            let waiting = Statement::from_string(
                DbBackend::Postgres,
                "SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while ctx
                    .db
                    .query_one_raw(waiting.clone())
                    .await
                    .unwrap()
                    .is_none()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the deletion did not wait for the version being created");
            versioning.commit().await.unwrap();
        });
        seeded.unwrap();

        for id in [first.id, second.id] {
            let stored = schema_schemas::Entity::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.origin_template_id, None);
            assert_eq!(stored.origin_status, "detached");
        }
    })
    .await;
}
