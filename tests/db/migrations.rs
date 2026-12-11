use futures::FutureExt;
use loco_rs::app::Hooks;
use migration::{Migrator, MigratorTrait};
use sea_orm::Database;
use yorishiro::App;

async fn race_migrations(url: &str) {
    let options = || {
        let mut options = sea_orm::ConnectOptions::new(url);
        options.min_connections(1).max_connections(1);
        options
    };
    let first = Database::connect(options()).await.unwrap();
    let second = Database::connect(options()).await.unwrap();
    let barrier = tokio::sync::Barrier::new(2);
    let migrate = async |conn: &sea_orm::DatabaseConnection| {
        barrier.wait().await;
        Migrator::up(conn, None).await
    };
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        tokio::join!(migrate(&first), migrate(&second))
    })
    .await;
    let versions = Migrator::get_applied_migrations(&first).await;
    first.close().await.unwrap();
    second.close().await.unwrap();
    let (first, second) = outcome.expect("migrations must not wait for an extra pool connection");
    first.unwrap();
    second.unwrap();
    assert_eq!(versions.unwrap().len(), Migrator::migrations().len());
}

#[tokio::test]
async fn concurrent_first_postgres_migrations_use_one_connection_each() {
    if !crate::require_postgres_backend() {
        return;
    }
    let _environment = crate::EnvironmentRead::enter();
    let config = App::load_config(&loco_rs::environment::Environment::Test)
        .await
        .unwrap();
    let uri = crate::requests::postgres::create(&config.database.uri).await;
    let outcome = std::panic::AssertUnwindSafe(race_migrations(&uri))
        .catch_unwind()
        .await;
    crate::requests::postgres::drop(&uri).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn concurrent_first_sqlite_migrations_serialize_before_reading_versions() {
    if !crate::require_sqlite_backend() {
        return;
    }
    yorishiro::db::register_sqlite_extensions();
    let directory = tempfile::tempdir().unwrap();
    let uri = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("migrations.sqlite").display()
    );
    race_migrations(&uri).await;
}

async fn verify_user_tag_backfill(uri: &str) {
    use sea_orm::sea_query::{Alias, Query};
    use sea_orm::{ConnectionTrait, EntityTrait};
    use serde_json::json;
    use uuid::Uuid;
    use yorishiro::models::user_users;

    let db = Database::connect(uri).await.unwrap();
    let old_versions = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == "m20261211_000025_user_resource_tags")
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(old_versions).unwrap()))
        .await
        .unwrap();
    let names = [Some("  Émilie \"Example\"  "), None];
    let mut users = Vec::new();
    for (index, name) in names.into_iter().enumerate() {
        let id = Uuid::now_v7();
        let row = Query::insert()
            .into_table(Alias::new("user_users"))
            .columns(["id", "email", "password_hash", "display_name", "created_at"].map(Alias::new))
            .values_panic([
                id.into(),
                format!("legacy-{index}@example.com").into(),
                "legacy-hash".into(),
                name.into(),
                chrono::Utc::now().fixed_offset().into(),
            ])
            .to_owned();
        db.execute(&row).await.unwrap();
        users.push((id, name));
    }
    Migrator::up(&db, None).await.unwrap();
    for (id, name) in users {
        let user = user_users::Entity::find_by_id(id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(user.id, id);
        assert_eq!(
            user.resource_tags,
            name.map_or_else(|| json!({}), |name| json!({"Name": name})),
        );
    }
    db.close().await.unwrap();
}

async fn verify_resource_name_backfill(uri: &str) {
    use sea_orm::sea_query::{Alias, Query, Value};
    use sea_orm::{ConnectionTrait, EntityTrait};
    use serde_json::json;
    use uuid::Uuid;
    use yorishiro::models::{access_keys, tenant_tenants, workspace_workspaces};

    let db = Database::connect(uri).await.unwrap();
    let before = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == "m20261211_000031_drop_name_columns")
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(before).unwrap()))
        .await
        .unwrap();
    let (tenant, workspace, key) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let now = chrono::Utc::now().fixed_offset();
    for (table, columns, values) in [
        (
            "tenant_tenants",
            vec!["id", "name", "created_at", "resource_tags"],
            vec![
                tenant.into(),
                "old tenant".into(),
                now.into(),
                json!({"Name":"custom","team":"ops"}).into(),
            ],
        ),
        (
            "workspace_workspaces",
            vec!["id", "tenant_id", "name", "created_at", "resource_tags"],
            vec![
                workspace.into(),
                tenant.into(),
                "old workspace".into(),
                now.into(),
                json!({"team":"ops"}).into(),
            ],
        ),
        (
            "access_keys",
            vec![
                "id",
                "tenant_id",
                "name",
                "created_at",
                "key_hash",
                "key_prefix",
            ],
            vec![
                key.into(),
                tenant.into(),
                "old key".into(),
                now.into(),
                Value::from(vec![1_u8]),
                "test".into(),
            ],
        ),
    ] {
        let row = Query::insert()
            .into_table(Alias::new(table))
            .columns(columns.into_iter().map(Alias::new))
            .values_panic(values.into_iter().map(Into::into))
            .to_owned();
        db.execute(&row).await.unwrap();
    }
    Migrator::up(&db, None).await.unwrap();
    let tenant = tenant_tenants::Entity::find_by_id(tenant)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let workspace = workspace_workspaces::Entity::find_by_id(workspace)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let key = access_keys::Entity::find_by_id(key)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tenant.resource_tags, json!({"Name":"custom","team":"ops"}));
    assert_eq!(
        workspace.resource_tags,
        json!({"Name":"old workspace","team":"ops"})
    );
    assert_eq!(key.resource_tags, json!({"Name":"old key"}));
    db.close().await.unwrap();
}

#[tokio::test]
async fn user_display_names_migrate_to_name_tags() {
    let _environment = crate::EnvironmentRead::enter();
    if crate::require_sqlite_backend() {
        yorishiro::db::register_sqlite_extensions();
        let directory = tempfile::tempdir().unwrap();
        let uri = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("user-tags.sqlite").display()
        );
        verify_user_tag_backfill(&uri).await;
        verify_resource_name_backfill(&format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("resource-tags.sqlite").display()
        ))
        .await;
    } else {
        let config = App::load_config(&loco_rs::environment::Environment::Test)
            .await
            .unwrap();
        let uri = crate::requests::postgres::create(&config.database.uri).await;
        let outcome = std::panic::AssertUnwindSafe(verify_user_tag_backfill(&uri))
            .catch_unwind()
            .await;
        crate::requests::postgres::drop(&uri).await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        let uri = crate::requests::postgres::create(&config.database.uri).await;
        let outcome = std::panic::AssertUnwindSafe(verify_resource_name_backfill(&uri))
            .catch_unwind()
            .await;
        crate::requests::postgres::drop(&uri).await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}

#[tokio::test]
async fn delete_path_indexes_exist_and_the_tenant_role_cannot_read_the_credit_ledger() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    crate::requests::boot_request::<App, _, _>(|_request, ctx| async move {
        let backend = ctx.db.get_database_backend();
        let sql = if backend == DbBackend::Postgres {
            "SELECT indexname AS name FROM pg_indexes WHERE schemaname = current_schema()"
        } else {
            "SELECT name FROM sqlite_master WHERE type = 'index'"
        };
        let names: Vec<String> = ctx
            .db
            .query_all_raw(Statement::from_string(backend, sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("", "name").unwrap())
            .collect();
        for index in [
            "entity_embeddings_entity_idx",
            "api_events_created_at_idx",
        ] {
            assert!(names.iter().any(|name| name == index), "{index}");
        }
        for index in [
            "entity_embeddings_workspace_idx",
            "schema_schemas_workspace_id_idx",
            "template_templates_tenant_id_idx",
            "template_reviews_template_idx",
            "template_versions_template_idx",
            "workspace_schema_forks_workspace_idx",
        ] {
            assert!(!names.iter().any(|name| name == index), "{index}");
        }
        if backend == DbBackend::Postgres {
            let granted = ctx
                .db
                .query_one_raw(Statement::from_string(
                    backend,
                    "SELECT has_table_privilege('yorishiro_app', 'compute_credit_ledger', 'SELECT') AS granted",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<bool>("", "granted")
                .unwrap();
            assert!(!granted);
            // Only the two-argument authentication function is called, so the one-argument form is gone.
            let legacy = ctx
                .db
                .query_one_raw(Statement::from_string(
                    backend,
                    "SELECT to_regprocedure('authenticate_access_key(bytea)') IS NOT NULL AS present",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<bool>("", "present")
                .unwrap();
            assert!(!legacy);
        }
    })
    .await;
}
