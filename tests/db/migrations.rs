use futures::FutureExt;
use futures::future::BoxFuture;
use loco_rs::app::Hooks;
use migration::{Migrator, MigratorTrait};
use sea_orm::{ConnectionTrait, Database};
use yorishiro::App;

async fn race_migrations(url: &str) {
    let options = || {
        let mut options = sea_orm::ConnectOptions::new(url);
        options.min_connections(1).max_connections(1);
        options
    };
    let first = Database::connect(options()).await.unwrap();
    let second = Database::connect(options()).await.unwrap();
    // sqlx waits five seconds for a lock by default, which a migration run can exceed under load.
    for conn in [&first, &second] {
        if conn.get_database_backend() == sea_orm::DbBackend::Sqlite {
            conn.execute_unprepared("PRAGMA busy_timeout = 120000")
                .await
                .unwrap();
        }
    }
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

/// Runs `check` against an empty database of the backend under test.
async fn on_empty_database(check: impl for<'a> Fn(&'a str) -> BoxFuture<'a, ()> + Send + Sync) {
    if crate::require_sqlite_backend() {
        yorishiro::db::register_sqlite_extensions();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("migrations.sqlite");
        check(&format!("sqlite://{}?mode=rwc", path.display())).await;
    } else {
        let config = App::load_config(&loco_rs::environment::Environment::Test)
            .await
            .unwrap();
        let uri = crate::requests::postgres::create(&config.database.uri).await;
        let outcome = std::panic::AssertUnwindSafe(check(&uri))
            .catch_unwind()
            .await;
        crate::requests::postgres::drop(&uri).await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}

const LAST_REPLACED: &str = "m20261218_000032_memory_provenance";

/// Rewrites the history as one that a build from before the baseline recorded.
async fn record_replaced_history(db: &sea_orm::DatabaseConnection, versions: &[&str]) {
    db.execute_unprepared("DELETE FROM seaql_migrations")
        .await
        .unwrap();
    for version in versions {
        db.execute_unprepared(&format!(
            "INSERT INTO seaql_migrations (version, applied_at) VALUES ('{version}', 1)"
        ))
        .await
        .unwrap();
    }
}

async fn recorded_versions(db: &sea_orm::DatabaseConnection) -> Vec<String> {
    Migrator::get_migration_models(db)
        .await
        .unwrap()
        .into_iter()
        .map(|model| model.version)
        .collect()
}

/// Adopts a replaced history that ends at `LAST_REPLACED` or continues with `later` migrations.
async fn verify_history_adoption(uri: &str, later: usize) {
    let db = Database::connect(uri).await.unwrap();
    let migrations = Migrator::migrations();
    let names: Vec<&str> = migrations
        .iter()
        .map(|migration| migration.name())
        .collect();
    // The baseline alone is the schema the replaced history produced.
    let baseline = names.iter().filter(|name| **name < "m20261222").count();
    let applied = u32::try_from(baseline + later).unwrap();
    Migrator::up(&db, Some(applied)).await.unwrap();

    let short = [
        "m20261020_000000_tenancy",
        "m20261217_000031_session_credentials",
    ];
    record_replaced_history(&db, &short).await;
    for error in [
        Migrator::up(&db, None).await.unwrap_err(),
        Migrator::status(&db).await.unwrap_err(),
    ] {
        assert!(error.to_string().contains("20261219-1"), "{error}");
    }
    assert_eq!(recorded_versions(&db).await, short);

    let mut history = vec!["m20261020_000000_tenancy", LAST_REPLACED];
    history.extend(&names[baseline..baseline + later]);
    record_replaced_history(&db, &history).await;
    Migrator::status(&db).await.unwrap();
    db.close().await.unwrap();
    // Two processes starting together adopt the history once, and a third start changes nothing.
    race_migrations(uri).await;
    let db = Database::connect(uri).await.unwrap();
    Migrator::up(&db, None).await.unwrap();
    assert_eq!(recorded_versions(&db).await, names);
    Migrator::status(&db).await.unwrap();
    // Recording a pending migration without running it would leave its schema missing.
    for probe in [
        "SELECT assume_role_policy FROM iam_roles",
        "SELECT oauth_key_id FROM access_keys",
        "SELECT listing_tags FROM template_templates",
        "SELECT last_at FROM entity_reference_counts",
    ] {
        db.execute_unprepared(probe).await.unwrap();
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn replaced_history_is_adopted_and_an_older_one_is_refused() {
    let _environment = crate::EnvironmentRead::enter();
    // The published release stops at the last replaced migration; production had applied four more.
    for later in [0, 4] {
        on_empty_database(move |uri| Box::pin(verify_history_adoption(uri, later))).await;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one seeded workspace pair serves every reference it can violate"
)]
async fn verify_schema_references(uri: &str) {
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query, Value};
    use serde_json::json;
    use uuid::Uuid;

    let db = Database::connect(uri).await.unwrap();
    Migrator::up(&db, None).await.unwrap();

    let [tenant, workspace, archived, active, entity] = std::array::from_fn(|_| Uuid::new_v4());
    let [fork_workspace, fork_schema, fork, fork_head] = std::array::from_fn(|_| Uuid::new_v4());
    let now = chrono::Utc::now().fixed_offset();
    let insert = |table: &str, columns: &[&str], values: Vec<Value>| {
        Query::insert()
            .into_table(Alias::new(table))
            .columns(columns.iter().map(|column| Alias::new(*column)))
            .values_panic(values.into_iter().map(Into::into))
            .to_owned()
    };
    db.execute(&insert(
        "tenant_tenants",
        &["id", "created_at"],
        vec![tenant.into(), now.into()],
    ))
    .await
    .unwrap();
    for (id, name) in [(workspace, "source"), (fork_workspace, "fork")] {
        db.execute(&insert(
            "workspace_workspaces",
            &["id", "tenant_id", "name", "name_key", "created_at"],
            vec![
                id.into(),
                tenant.into(),
                name.into(),
                name.into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();
    }
    for (body, workspace, name) in [
        (active, workspace, "source"),
        (fork_schema, fork_workspace, "fork"),
    ] {
        db.execute(&insert(
            "schema_bodies",
            &["id", "workspace_id", "tenant_id", "name", "name_key"],
            vec![
                body.into(),
                workspace.into(),
                tenant.into(),
                name.into(),
                name.into(),
            ],
        ))
        .await
        .unwrap();
    }
    let definition = |name: &str| json!({"name":name,"entity_types":{}});
    for (id, workspace, body, version, status) in [
        (archived, workspace, active, 1, "archived"),
        (Uuid::new_v4(), workspace, active, 2, "active"),
        (Uuid::new_v4(), fork_workspace, fork_schema, 1, "active"),
    ] {
        db.execute(&insert(
            "schema_schemas",
            &[
                "id",
                "tenant_id",
                "workspace_id",
                "schema_body_id",
                "name",
                "version",
                "status",
                "definition",
                "created_at",
            ],
            vec![
                id.into(),
                tenant.into(),
                workspace.into(),
                body.into(),
                "note".into(),
                version.into(),
                status.into(),
                definition("note").into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();
    }
    db.execute(&insert(
        "entity_entities",
        &[
            "id",
            "workspace_id",
            "schema_id",
            "schema_version",
            "entity_type",
            "data",
            "embedding_sync_token",
            "created_at",
            "updated_at",
        ],
        vec![
            entity.into(),
            workspace.into(),
            active.into(),
            2.into(),
            "Note".into(),
            json!({}).into(),
            "token".into(),
            now.into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();
    db.execute(&insert(
        "workspace_schema_forks",
        &[
            "id",
            "tenant_id",
            "workspace_id",
            "source_workspace_id",
            "source_schema_body_id",
            "source_schema_version",
            "source_schema_name",
            "fork_schema_body_id",
            "fork_schema_version",
            "created_at",
            "updated_at",
        ],
        vec![
            fork.into(),
            tenant.into(),
            fork_workspace.into(),
            workspace.into(),
            active.into(),
            2.into(),
            "note".into(),
            fork_schema.into(),
            1.into(),
            now.into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();
    db.execute(&insert(
        "workspace_schema_fork_heads",
        &[
            "id",
            "tenant_id",
            "workspace_id",
            "fork_id",
            "schema_body_id",
            "schema_version",
            "created_at",
        ],
        vec![
            fork_head.into(),
            tenant.into(),
            fork_workspace.into(),
            fork.into(),
            fork_schema.into(),
            1.into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();

    // A reference names the body and a version, so an older version stays valid and a version row's own ID does not.
    db.execute(
        &Query::update()
            .table(Alias::new("entity_entities"))
            .value(Alias::new("schema_version"), 1)
            .and_where(Expr::col(Alias::new("id")).eq(entity))
            .to_owned(),
    )
    .await
    .unwrap();
    for (body, version) in [(active, 99), (fork_schema, 1), (archived, 1)] {
        let error = db
            .execute(
                &Query::update()
                    .table(Alias::new("entity_entities"))
                    .value(Alias::new("schema_id"), body)
                    .value(Alias::new("schema_version"), version)
                    .and_where(Expr::col(Alias::new("id")).eq(entity))
                    .to_owned(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.sql_err(),
                Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_))
            ),
            "{error}"
        );
    }
    let error = db
        .execute(
            &Query::update()
                .table(Alias::new("entity_entities"))
                .value(Alias::new("schema_id"), Option::<Uuid>::None)
                .and_where(Expr::col(Alias::new("id")).eq(entity))
                .to_owned(),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .to_ascii_lowercase()
            .replace('-', " ")
            .contains("not null"),
        "{error}"
    );
    let active_conflict = db
        .execute(
            &Query::update()
                .table(Alias::new("schema_schemas"))
                .value(Alias::new("status"), "active")
                .and_where(Expr::col(Alias::new("id")).eq(archived))
                .to_owned(),
        )
        .await
        .unwrap_err();
    assert!(
        active_conflict
            .to_string()
            .to_ascii_lowercase()
            .contains("unique"),
        "{active_conflict}"
    );
    let missing_body = db
        .execute(&insert(
            "schema_schemas",
            &[
                "id",
                "tenant_id",
                "workspace_id",
                "schema_body_id",
                "name",
                "version",
                "status",
                "definition",
                "created_at",
            ],
            vec![
                Uuid::new_v4().into(),
                tenant.into(),
                workspace.into(),
                fork_schema.into(),
                "wrong-body".into(),
                99.into(),
                "archived".into(),
                definition("wrong-body").into(),
                now.into(),
            ],
        ))
        .await
        .unwrap_err();
    assert!(
        missing_body
            .to_string()
            .to_ascii_lowercase()
            .contains("foreign key"),
        "{missing_body}"
    );
    for (column, invalid) in [
        ("source_schema_version", Value::from(99)),
        ("fork_schema_version", Value::from(99)),
        ("source_schema_body_id", Value::from(fork_schema)),
        ("fork_schema_body_id", Value::from(active)),
    ] {
        let error = db
            .execute(
                &Query::update()
                    .table(Alias::new("workspace_schema_forks"))
                    .value(Alias::new(column), invalid)
                    .and_where(Expr::col(Alias::new("id")).eq(fork))
                    .to_owned(),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .to_ascii_lowercase()
                .contains("foreign key"),
            "{column}: {error}"
        );
    }
    let invalid_head = db
        .execute(&insert(
            "workspace_schema_fork_heads",
            &[
                "id",
                "tenant_id",
                "workspace_id",
                "fork_id",
                "schema_body_id",
                "schema_version",
                "created_at",
            ],
            vec![
                Uuid::new_v4().into(),
                tenant.into(),
                fork_workspace.into(),
                fork.into(),
                fork_schema.into(),
                99.into(),
                now.into(),
            ],
        ))
        .await
        .unwrap_err();
    assert!(
        invalid_head
            .to_string()
            .to_ascii_lowercase()
            .contains("foreign key"),
        "{invalid_head}"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn schema_references_name_an_exact_version_of_their_own_workspace() {
    let _environment = crate::EnvironmentRead::enter();
    on_empty_database(|uri| Box::pin(verify_schema_references(uri))).await;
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
        }
    })
    .await;
}
