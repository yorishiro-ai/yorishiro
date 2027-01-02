use futures::FutureExt;
use loco_rs::app::Hooks;
use migration::{Migrator, MigratorTrait, SchemaManager};
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query, Value};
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

async fn verify_user_tag_backfill(uri: &str) {
    use sea_orm::EntityTrait;
    use serde_json::json;
    use uuid::Uuid;
    use yorishiro::models::user_users;

    let db = Database::connect(uri).await.unwrap();
    let old_versions = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == "m20261211_000025_names_and_tags")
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
        .position(|migration| migration.name() == "m20261211_000025_names_and_tags")
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(before).unwrap()))
        .await
        .unwrap();
    let (tenant, workspace, key) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let now = chrono::Utc::now().fixed_offset();
    for (table, columns, values) in [
        (
            "tenant_tenants",
            vec!["id", "name", "created_at"],
            vec![tenant.into(), "old tenant".into(), now.into()],
        ),
        (
            "workspace_workspaces",
            vec!["id", "tenant_id", "name", "created_at"],
            vec![
                workspace.into(),
                tenant.into(),
                "old workspace".into(),
                now.into(),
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
    verify_policy_name_collisions(&db, tenant, now).await;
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
    assert_eq!(tenant.resource_tags, json!({"Name":"old tenant"}));
    assert_eq!(workspace.resource_tags, json!({"Name":"old workspace"}));
    assert_eq!(
        workspace.name,
        format!("workspace-{}", workspace.id.simple())
    );
    assert_eq!(workspace.name_key, workspace.name);
    assert_eq!(key.resource_tags, json!({"Name":"old key"}));
    db.close().await.unwrap();
}

#[expect(
    clippy::too_many_lines,
    reason = "keep the legacy policy and attachment fixture with its migration assertions"
)]
async fn verify_policy_name_collisions(
    db: &sea_orm::DatabaseConnection,
    tenant: uuid::Uuid,
    now: chrono::DateTime<chrono::FixedOffset>,
) {
    use sea_orm::ConnectionTrait;
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
    use uuid::Uuid;

    let [first, renamed, occupied, group, attachment] = std::array::from_fn(|_| Uuid::new_v4());
    let occupied_name = format!("policy-{}", renamed.simple());
    for (id, name, created_at) in [
        (first, "Reader", now - chrono::Duration::seconds(1)),
        (renamed, "reader", now),
        (occupied, &occupied_name, now),
    ] {
        db.execute(
            &Query::insert()
                .into_table(Alias::new("iam_policies"))
                .columns(["id", "tenant_id", "name", "created_at", "updated_at"].map(Alias::new))
                .values_panic([
                    id.into(),
                    tenant.into(),
                    name.into(),
                    created_at.into(),
                    now.into(),
                ])
                .to_owned(),
        )
        .await
        .unwrap();
    }
    for (table, columns, values) in [
        (
            "iam_groups",
            vec![
                "id",
                "tenant_id",
                "name",
                "name_key",
                "created_at",
                "updated_at",
            ],
            vec![
                group.into(),
                tenant.into(),
                "readers".into(),
                "readers".into(),
                now.into(),
                now.into(),
            ],
        ),
        (
            "iam_group_policy_attachments",
            vec!["id", "tenant_id", "group_id", "policy_id", "created_at"],
            vec![
                attachment.into(),
                tenant.into(),
                group.into(),
                renamed.into(),
                now.into(),
            ],
        ),
    ] {
        db.execute(
            &Query::insert()
                .into_table(Alias::new(table))
                .columns(columns.into_iter().map(Alias::new))
                .values_panic(values)
                .to_owned(),
        )
        .await
        .unwrap();
    }
    Migrator::up(db, None).await.unwrap();
    for (id, expected) in [
        (first, "Reader".to_owned()),
        (renamed, format!("{occupied_name}-1")),
        (occupied, occupied_name),
    ] {
        let row = db
            .query_one(
                Query::select()
                    .columns(["name", "name_key"].map(Alias::new))
                    .from(Alias::new("iam_policies"))
                    .and_where(Expr::col(Alias::new("id")).eq(id)),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>("", "name").unwrap(), expected);
        assert_eq!(
            row.try_get::<String>("", "name_key").unwrap(),
            expected.to_ascii_lowercase()
        );
    }
    let row = db
        .query_one(
            Query::select()
                .column(Alias::new("policy_id"))
                .from(Alias::new("iam_group_policy_attachments"))
                .and_where(Expr::col(Alias::new("id")).eq(attachment)),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<Uuid>("", "policy_id").unwrap(), renamed);
}

#[expect(
    clippy::too_many_lines,
    reason = "one legacy template and its four references must cross the same migration"
)]
async fn verify_template_references(uri: &str) {
    use sea_orm::ConnectionTrait;
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query, Value};
    use serde_json::json;
    use uuid::Uuid;

    let db = Database::connect(uri).await.unwrap();
    let before = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == "m20261211_000025_names_and_tags")
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(before).unwrap()))
        .await
        .unwrap();

    let official = Uuid::nil();
    let [legacy, tenant, fork, version, review, workspace, schema] =
        std::array::from_fn(|_| Uuid::now_v7());
    let now = chrono::Utc::now().fixed_offset();
    let definition = json!({"name":"general-notes","entity_types":{}});
    let insert = |table: &str, columns: &[&str], values: Vec<Value>| {
        Query::insert()
            .into_table(Alias::new(table))
            .columns(columns.iter().map(|column| Alias::new(*column)))
            .values_panic(values.into_iter().map(Into::into))
            .to_owned()
    };
    for id in [official, tenant] {
        db.execute(&insert(
            "tenant_tenants",
            &["id", "name", "created_at"],
            vec![id.into(), "legacy tenant".into(), now.into()],
        ))
        .await
        .unwrap();
    }
    let templates = [
        (legacy, official, "general-notes", None),
        (fork, tenant, "fork", Some(legacy)),
    ];
    for (id, owner, name, parent) in templates {
        db.execute(&insert(
            "template_templates",
            &[
                "id",
                "tenant_id",
                "name",
                "definition",
                "tags",
                "fork_of",
                "created_at",
                "updated_at",
            ],
            vec![
                id.into(),
                owner.into(),
                name.into(),
                definition.clone().into(),
                json!(["notes"]).into(),
                parent.into(),
                now.into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();
    }
    for (table, row) in [
        (
            "template_versions",
            insert(
                "template_versions",
                &[
                    "id",
                    "template_id",
                    "version",
                    "definition",
                    "status",
                    "created_at",
                ],
                vec![
                    version.into(),
                    legacy.into(),
                    1.into(),
                    definition.clone().into(),
                    "stable".into(),
                    now.into(),
                ],
            ),
        ),
        (
            "template_reviews",
            insert(
                "template_reviews",
                &[
                    "id",
                    "template_id",
                    "tenant_id",
                    "rating",
                    "created_at",
                    "updated_at",
                ],
                vec![
                    review.into(),
                    legacy.into(),
                    tenant.into(),
                    5_i16.into(),
                    now.into(),
                    now.into(),
                ],
            ),
        ),
        (
            "workspace_workspaces",
            insert(
                "workspace_workspaces",
                &["id", "tenant_id", "name", "created_at"],
                vec![
                    workspace.into(),
                    tenant.into(),
                    "legacy workspace".into(),
                    now.into(),
                ],
            ),
        ),
        (
            "schema_schemas",
            insert(
                "schema_schemas",
                &[
                    "id",
                    "workspace_id",
                    "tenant_id",
                    "name",
                    "definition",
                    "origin_template_id",
                    "created_at",
                ],
                vec![
                    schema.into(),
                    workspace.into(),
                    tenant.into(),
                    "general-notes".into(),
                    definition.into(),
                    legacy.into(),
                    now.into(),
                ],
            ),
        ),
    ] {
        db.execute(&row)
            .await
            .unwrap_or_else(|err| panic!("insert {table}: {err}"));
    }

    Migrator::up(&db, None).await.unwrap();
    let expected = Uuid::parse_str("22374310-21f5-4437-b28e-24b9763bcd19").unwrap();
    for (table, column, id) in [
        ("template_templates", "fork_of", fork),
        ("template_versions", "template_id", version),
        ("template_reviews", "template_id", review),
        ("schema_schemas", "origin_template_id", schema),
    ] {
        let row = db
            .query_one(
                Query::select()
                    .column(Alias::new(column))
                    .from(Alias::new(table))
                    .and_where(Expr::col(Alias::new("id")).eq(id)),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.try_get::<Uuid>("", column).unwrap(),
            expected,
            "{table}.{column}"
        );
    }
    let mut listing = Query::select();
    listing
        .columns(["id", "categories", "resource_tags"].map(Alias::new))
        .from(Alias::new("template_templates"))
        .and_where(Expr::col(Alias::new("tenant_id")).eq(official));
    let rows = db.query_all(&listing).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<Uuid>("", "id").unwrap(), expected);
    assert_eq!(
        rows[0]
            .try_get::<serde_json::Value>("", "categories")
            .unwrap(),
        json!(["notes"])
    );
    assert_eq!(
        rows[0]
            .try_get::<serde_json::Value>("", "resource_tags")
            .unwrap(),
        json!({})
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn template_migration_preserves_references_to_official_templates() {
    let _environment = crate::EnvironmentRead::enter();
    if crate::require_sqlite_backend() {
        yorishiro::db::register_sqlite_extensions();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("templates.sqlite");
        verify_template_references(&format!("sqlite://{}?mode=rwc", path.display())).await;
    } else {
        let config = App::load_config(&loco_rs::environment::Environment::Test)
            .await
            .unwrap();
        let uri = crate::requests::postgres::create(&config.database.uri).await;
        let outcome = std::panic::AssertUnwindSafe(verify_template_references(&uri))
            .catch_unwind()
            .await;
        crate::requests::postgres::drop(&uri).await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "seed legacy versions and their references before applying the migration"
)]
async fn verify_schema_reference_backfill(uri: &str) {
    use sea_orm::ConnectionTrait;
    use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query, Value};
    use serde_json::json;
    use uuid::Uuid;

    let db = Database::connect(uri).await.unwrap();
    let before = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == "m20261212_000027_schema_identity")
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(before).unwrap()))
        .await
        .unwrap();

    let [tenant, workspace, archived, active, entity, snapshot, job] =
        std::array::from_fn(|_| Uuid::new_v4());
    let [fork_workspace, fork_schema, fork, fork_head, relation] =
        std::array::from_fn(|_| Uuid::new_v4());
    let orphan = Uuid::new_v4();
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
    for id in [workspace, fork_workspace] {
        db.execute(&insert(
            "workspace_workspaces",
            &["id", "tenant_id", "created_at"],
            vec![id.into(), tenant.into(), now.into()],
        ))
        .await
        .unwrap();
    }
    let definition = |name: &str| {
        json!({"name":name,"entity_types":{"Note":{
            "fields":{"tags":{"type":"array","items":{"type":"string"}}}
        }}})
    };
    for (workspace, id, version, name, status) in [
        (workspace, archived, 1, "original", "archived"),
        (workspace, active, 1, "revised", "active"),
        (fork_workspace, fork_schema, 1, "original", "active"),
    ] {
        db.execute(&insert(
            "schema_schemas",
            &[
                "id",
                "tenant_id",
                "workspace_id",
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
                name.into(),
                version.into(),
                status.into(),
                definition(name).into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();
    }
    db.execute(
        &Query::update()
            .table(Alias::new("workspace_workspaces"))
            .value(Alias::new("schema_id"), archived)
            .and_where(Expr::col(Alias::new("id")).eq(workspace))
            .to_owned(),
    )
    .await
    .unwrap();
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
            archived.into(),
            1.into(),
            "Note".into(),
            json!({"tags":["live"]}).into(),
            "token".into(),
            now.into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();
    // The active row supplies the body ID, but a snapshot for a missing version stays unresolved.
    for (id, legacy_schema, legacy_version) in [(snapshot, archived, 1), (orphan, active, 2)] {
        db.execute(&insert(
            "entity_snapshots",
            &[
                "id",
                "workspace_id",
                "schema_id",
                "schema_version",
                "entity_id",
                "job_id",
                "data",
                "created_at",
            ],
            vec![
                id.into(),
                workspace.into(),
                legacy_schema.into(),
                legacy_version.into(),
                entity.into(),
                job.into(),
                json!({"tags":["before"]}).into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();
    }

    db.execute(&insert(
        "workspace_schema_forks",
        &[
            "id",
            "tenant_id",
            "workspace_id",
            "source_workspace_id",
            "source_schema_id",
            "source_schema_version",
            "source_schema_name",
            "fork_schema_id",
            "created_at",
            "updated_at",
        ],
        vec![
            fork.into(),
            tenant.into(),
            fork_workspace.into(),
            workspace.into(),
            archived.into(),
            1.into(),
            "original".into(),
            fork_schema.into(),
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
            "schema_id",
            "created_at",
        ],
        vec![
            fork_head.into(),
            tenant.into(),
            fork_workspace.into(),
            fork.into(),
            fork_schema.into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();

    db.execute(&insert(
        "entity_relations",
        &[
            "id",
            "workspace_id",
            "source_id",
            "target_id",
            "relation_type",
            "created_at",
        ],
        vec![
            relation.into(),
            workspace.into(),
            entity.into(),
            entity.into(),
            "related".into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();
    Migrator::up(&db, None).await.unwrap();
    for body in [active, fork_schema] {
        let row = db
            .query_one(
                Query::select()
                    .columns(["tenant_id", "name", "name_key"].map(Alias::new))
                    .from(Alias::new("schema_bodies"))
                    .and_where(Expr::col(Alias::new("id")).eq(body)),
            )
            .await
            .unwrap()
            .unwrap();
        let expected = format!("schema-{}", body.simple());
        assert_eq!(row.try_get::<Uuid>("", "tenant_id").unwrap(), tenant);
        assert_eq!(row.try_get::<String>("", "name").unwrap(), expected);
        assert_eq!(row.try_get::<String>("", "name_key").unwrap(), expected);
    }
    let orphan_row = db
        .query_one(
            Query::select()
                .columns(["schema_id", "unresolved_schema_id", "data"].map(Alias::new))
                .from(Alias::new("entity_snapshots"))
                .and_where(Expr::col(Alias::new("id")).eq(orphan)),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        orphan_row.try_get::<Option<Uuid>>("", "schema_id").unwrap(),
        None
    );
    assert_eq!(
        orphan_row
            .try_get::<Uuid>("", "unresolved_schema_id")
            .unwrap(),
        active
    );
    assert_eq!(
        orphan_row.try_get::<serde_json::Value>("", "data").unwrap(),
        json!({"tags":["before"]})
    );
    let row = db
        .query_one(
            Query::select()
                .columns(["source_id", "target_id"].map(Alias::new))
                .from(Alias::new("entity_relations"))
                .and_where(Expr::col(Alias::new("id")).eq(relation)),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<Uuid>("", "source_id").unwrap(), entity);
    assert_eq!(row.try_get::<Uuid>("", "target_id").unwrap(), entity);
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
    for (table, id, body_column, version_column, expected_body, version) in [
        (
            "schema_bodies",
            active,
            "id",
            "last_issued_version",
            active,
            2,
        ),
        (
            "schema_bodies",
            fork_schema,
            "id",
            "last_issued_version",
            fork_schema,
            1,
        ),
        (
            "entity_entities",
            entity,
            "schema_id",
            "schema_version",
            active,
            2,
        ),
        (
            "entity_snapshots",
            snapshot,
            "schema_id",
            "schema_version",
            active,
            2,
        ),
        (
            "workspace_schema_forks",
            fork,
            "source_schema_body_id",
            "source_schema_version",
            active,
            2,
        ),
        (
            "workspace_schema_forks",
            fork,
            "fork_schema_body_id",
            "fork_schema_version",
            fork_schema,
            1,
        ),
        (
            "workspace_schema_fork_heads",
            fork_head,
            "schema_body_id",
            "schema_version",
            fork_schema,
            1,
        ),
    ] {
        let row = db
            .query_one(
                Query::select()
                    .columns([body_column, version_column].map(Alias::new))
                    .from(Alias::new(table))
                    .and_where(Expr::col(Alias::new("id")).eq(id)),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<Uuid>("", body_column).unwrap(), expected_body);
        assert_eq!(row.try_get::<i32>("", version_column).unwrap(), version);
    }
    for (table, column) in [
        ("schema_bodies", "active_version"),
        ("workspace_workspaces", "schema_id"),
        ("workspace_workspaces", "schema_body_id"),
        ("workspace_workspaces", "schema_version"),
        ("workspace_schema_forks", "source_schema_id"),
        ("workspace_schema_forks", "fork_schema_id"),
        ("workspace_schema_fork_heads", "schema_id"),
    ] {
        assert!(
            !SchemaManager::new(&db)
                .has_column(table, column)
                .await
                .unwrap(),
            "{table}.{column}"
        );
    }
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
    let versions = db
        .query_all(
            Query::select()
                .columns(["schema_body_id", "name", "definition"].map(Alias::new))
                .from(Alias::new("schema_schemas"))
                .and_where(Expr::col(Alias::new("workspace_id")).eq(workspace)),
        )
        .await
        .unwrap();
    assert_eq!(versions.len(), 2);
    for row in versions {
        assert_eq!(row.try_get::<Uuid>("", "schema_body_id").unwrap(), active);
        let name = row.try_get::<String>("", "name").unwrap();
        assert_eq!(
            row.try_get::<serde_json::Value>("", "definition").unwrap(),
            definition(&name)
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn schema_migration_backfills_body_and_exact_version_references() {
    let _environment = crate::EnvironmentRead::enter();
    if crate::require_sqlite_backend() {
        yorishiro::db::register_sqlite_extensions();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("schemas.sqlite");
        verify_schema_reference_backfill(&format!("sqlite://{}?mode=rwc", path.display())).await;
    } else {
        let config = App::load_config(&loco_rs::environment::Environment::Test)
            .await
            .unwrap();
        let uri = crate::requests::postgres::create(&config.database.uri).await;
        let outcome = std::panic::AssertUnwindSafe(verify_schema_reference_backfill(&uri))
            .catch_unwind()
            .await;
        crate::requests::postgres::drop(&uri).await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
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

#[expect(
    clippy::too_many_lines,
    reason = "the round trip reads as one sequence: apply, inspect, roll back, reapply"
)]
async fn verify_memory_provenance_migration(uri: &str) {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let db = Database::connect(uri).await.unwrap();
    // Apply exactly through the memory provenance migration; later migrations must not change this round trip.
    let provenance = Migrator::migrations()
        .iter()
        .position(|migration| migration.name().starts_with("m20261218_000032"))
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(provenance).unwrap()))
        .await
        .unwrap();
    Migrator::up(&db, Some(1)).await.unwrap();
    let backend = db.get_database_backend();
    let columns = async |table: &str| -> Vec<String> {
        let sql = if backend == DbBackend::Postgres {
            format!(
                "SELECT column_name AS name FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = '{table}'"
            )
        } else {
            format!("SELECT name FROM pragma_table_info('{table}')")
        };
        db.query_all_raw(Statement::from_string(backend, sql))
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.try_get::<String>("", "name").unwrap())
            .collect()
    };
    let (workspace, entity) = seed_entity(&db).await;
    let relate = async |status: &str| -> Result<uuid::Uuid, sea_orm::DbErr> {
        let id = uuid::Uuid::now_v7();
        db.execute(&insert(
            "entity_relations",
            &[
                "id",
                "workspace_id",
                "source_id",
                "target_id",
                "relation_type",
                "status",
                "created_at",
            ],
            vec![
                id.into(),
                workspace.into(),
                entity.into(),
                entity.into(),
                format!("related-{id}").into(),
                status.into(),
                chrono::Utc::now().fixed_offset().into(),
            ],
        ))
        .await?;
        Ok(id)
    };
    let status_of = async |id: uuid::Uuid| -> String {
        db.query_one(
            Query::select()
                .column(Alias::new("status"))
                .from(Alias::new("entity_relations"))
                .and_where(Expr::col(Alias::new("id")).eq(id)),
        )
        .await
        .unwrap()
        .unwrap()
        .try_get("", "status")
        .unwrap()
    };

    assert!(
        columns("entity_entities")
            .await
            .iter()
            .any(|name| name == "provenance")
    );
    let relation_columns = columns("entity_relations").await;
    for column in [
        "reference_version",
        "reference_updated_at",
        "referenced_at",
        "verified_by",
        "verification_method",
        "verified_at",
        "doubt_after",
        "demotion_reason",
        "demoted_at",
    ] {
        assert!(
            relation_columns.iter().any(|name| name == column),
            "{column}"
        );
    }
    let referenced = relate("reference").await.unwrap();
    relate("bogus").await.unwrap_err();

    Migrator::down(&db, Some(1)).await.unwrap();
    assert!(
        !columns("entity_entities")
            .await
            .iter()
            .any(|name| name == "provenance")
    );
    assert!(
        !columns("entity_relations")
            .await
            .iter()
            .any(|name| name == "reference_version")
    );
    assert_eq!(status_of(referenced).await, "deprecated");
    relate("reference").await.unwrap_err();

    Migrator::up(&db, None).await.unwrap();
    assert!(
        columns("entity_entities")
            .await
            .iter()
            .any(|name| name == "provenance")
    );
    assert!(
        columns("entity_relations")
            .await
            .iter()
            .any(|name| name == "reference_version")
    );
    relate("reference").await.unwrap();

    // The role rename round trips too, with whatever migrations sit above it.
    let rename = Migrator::migrations()
        .iter()
        .position(|migration| migration.name().starts_with("m20261222_000033"))
        .unwrap();
    let steps = u32::try_from(Migrator::migrations().len() - rename).unwrap();
    Migrator::down(&db, Some(steps)).await.unwrap();
    assert!(
        !columns("access_keys")
            .await
            .iter()
            .any(|name| name == "role_id")
    );
    assert!(
        columns("access_keys")
            .await
            .iter()
            .any(|name| name == "workload_role_id")
    );
    Migrator::up(&db, None).await.unwrap();
    assert!(
        columns("access_keys")
            .await
            .iter()
            .any(|name| name == "role_id")
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn memory_provenance_migration_round_trips_on_both_backends() {
    let _environment = crate::EnvironmentRead::enter();
    if crate::require_sqlite_backend() {
        yorishiro::db::register_sqlite_extensions();
        let directory = tempfile::tempdir().unwrap();
        let uri = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("memory-provenance.sqlite").display()
        );
        verify_memory_provenance_migration(&uri).await;
    } else {
        let config = App::load_config(&loco_rs::environment::Environment::Test)
            .await
            .unwrap();
        let uri = crate::requests::postgres::create(&config.database.uri).await;
        let outcome = std::panic::AssertUnwindSafe(verify_memory_provenance_migration(&uri))
            .catch_unwind()
            .await;
        crate::requests::postgres::drop(&uri).await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }
}

fn insert(
    table: &str,
    columns: &[&str],
    values: Vec<Value>,
) -> sea_orm::sea_query::InsertStatement {
    Query::insert()
        .into_table(Alias::new(table))
        .columns(columns.iter().map(|column| Alias::new(*column)))
        .values_panic(values.into_iter().map(Into::into))
        .to_owned()
}

/// Runs a migration check on a throwaway database of the backend under test.
#[expect(
    clippy::future_not_send,
    reason = "the check borrows its connection and runs on the test's own thread"
)]
async fn on_throwaway_database(check: impl AsyncFnOnce(&str)) {
    let _environment = crate::EnvironmentRead::enter();
    if crate::require_sqlite_backend() {
        yorishiro::db::register_sqlite_extensions();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollback.sqlite");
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

/// Applies every migration up to and including the one whose name starts with `through`.
async fn migrate_through(uri: &str, through: &str) -> sea_orm::DatabaseConnection {
    let db = Database::connect(uri).await.unwrap();
    let index = Migrator::migrations()
        .iter()
        .position(|migration| migration.name().starts_with(through))
        .unwrap();
    Migrator::up(&db, Some(u32::try_from(index + 1).unwrap()))
        .await
        .unwrap();
    db
}

/// Inserts one entity with its parents, from the schema identity migration on, and returns its workspace and id.
async fn seed_entity(db: &sea_orm::DatabaseConnection) -> (uuid::Uuid, uuid::Uuid) {
    let [tenant, workspace, body, schema, entity] = std::array::from_fn(|_| uuid::Uuid::now_v7());
    let now = chrono::Utc::now().fixed_offset();
    for row in [
        insert(
            "tenant_tenants",
            &["id", "created_at"],
            vec![tenant.into(), now.into()],
        ),
        insert(
            "workspace_workspaces",
            &["id", "tenant_id", "name", "name_key", "created_at"],
            vec![
                workspace.into(),
                tenant.into(),
                "seeded".into(),
                "seeded".into(),
                now.into(),
            ],
        ),
        insert(
            "schema_bodies",
            &[
                "id",
                "tenant_id",
                "workspace_id",
                "name",
                "name_key",
                "last_issued_version",
            ],
            vec![
                body.into(),
                tenant.into(),
                workspace.into(),
                "seeded".into(),
                "seeded".into(),
                1.into(),
            ],
        ),
        insert(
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
                schema.into(),
                tenant.into(),
                workspace.into(),
                body.into(),
                "seeded".into(),
                1.into(),
                "active".into(),
                serde_json::json!({}).into(),
                now.into(),
            ],
        ),
        insert(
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
                body.into(),
                1.into(),
                "Note".into(),
                serde_json::json!({}).into(),
                "token".into(),
                now.into(),
                now.into(),
            ],
        ),
    ] {
        db.execute(&row).await.unwrap();
    }
    (workspace, entity)
}

#[tokio::test]
async fn fork_source_rollback_restores_the_lookup_by_name() {
    if !crate::require_postgres_backend() {
        return;
    }
    on_throwaway_database(async |uri| {
        let db = migrate_through(uri, "m20261209_000023").await;
        let restored = async |signature: &str| -> (bool, bool, bool) {
            let row = db
                .query_one_raw(sea_orm::Statement::from_string(
                    sea_orm::DbBackend::Postgres,
                    format!(
                        "SELECT p IS NOT NULL AS present, \
                         COALESCE(has_function_privilege('yorishiro_app', p, 'EXECUTE'), false) AS app, \
                         COALESCE(has_function_privilege('public', p, 'EXECUTE'), false) AS public \
                         FROM (SELECT to_regprocedure('{signature}') AS p) f"
                    ),
                ))
                .await
                .unwrap()
                .unwrap();
            (
                row.try_get("", "present").unwrap(),
                row.try_get("", "app").unwrap(),
                row.try_get("", "public").unwrap(),
            )
        };
        let by_name = "workspace_schema_fork_latest_source(uuid,uuid,text)";
        Migrator::down(&db, Some(1)).await.unwrap();
        assert_eq!(restored(by_name).await, (true, true, false));
        Migrator::up(&db, Some(1)).await.unwrap();
        assert_eq!(restored(by_name).await, (false, false, false));
        db.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn versioning_rollback_refuses_soft_deleted_entities() {
    on_throwaway_database(async |uri| {
        let db = migrate_through(uri, "m20261212_000028").await;
        let (_, entity) = seed_entity(&db).await;
        let mark = async |deleted_at: Option<chrono::DateTime<chrono::FixedOffset>>| {
            db.execute(
                &Query::update()
                    .table(Alias::new("entity_entities"))
                    .value(Alias::new("deleted_at"), deleted_at)
                    .and_where(Expr::col(Alias::new("id")).eq(entity))
                    .to_owned(),
            )
            .await
            .unwrap();
        };
        mark(Some(chrono::Utc::now().fixed_offset())).await;
        let error = Migrator::down(&db, Some(1)).await.unwrap_err();
        assert!(matches!(error, sea_orm::DbErr::Migration(_)), "{error}");
        let schema = SchemaManager::new(&db);
        assert!(schema.has_table("entity_versions").await.unwrap());
        assert!(
            schema
                .has_column("entity_entities", "version")
                .await
                .unwrap()
        );
        assert!(
            schema
                .has_column("entity_entities", "deleted_at")
                .await
                .unwrap()
        );
        mark(None).await;
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(
            !schema
                .has_column("entity_entities", "deleted_at")
                .await
                .unwrap()
        );
        db.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the refused and restored trust policies share one migrated database"
)]
async fn iam_role_rollback_refuses_trust_policies_the_legacy_columns_cannot_hold() {
    use serde_json::json;
    on_throwaway_database(async |uri| {
        let db = migrate_through(uri, "m20261222_000033").await;
        let [tenant, role] = std::array::from_fn(|_| uuid::Uuid::now_v7());
        let now = chrono::Utc::now().fixed_offset();
        let statement = json!({
            "Effect": "Allow",
            "Principal": {"Federated": ["https://issuer.example"]},
            "Action": ["sts:AssumeRoleWithWebIdentity"],
            "Condition": {"StringEquals": {"issuer.example:aud": "audience", "issuer.example:sub": ["subject"]}},
        });
        let policy = |statements: serde_json::Value| json!({"Version": "2012-10-17", "Statement": statements});
        db.execute(&insert(
            "tenant_tenants",
            &["id", "created_at"],
            vec![tenant.into(), now.into()],
        ))
        .await
        .unwrap();
        db.execute(&insert(
            "iam_roles",
            &["id", "tenant_id", "public_key_pem", "policy", "created_at"],
            vec![
                role.into(),
                tenant.into(),
                "key".into(),
                "{}".into(),
                now.into(),
            ],
        ))
        .await
        .unwrap();
        let store = async |document: serde_json::Value| {
            db.execute(
                &Query::update()
                    .table(Alias::new("iam_roles"))
                    .value(Alias::new("assume_role_policy"), document)
                    .and_where(Expr::col(Alias::new("id")).eq(role))
                    .to_owned(),
            )
            .await
            .unwrap();
        };
        let mut denied = statement.clone();
        denied["Effect"] = json!("Deny");
        let mut two_subjects = statement.clone();
        two_subjects["Condition"]["StringEquals"]["issuer.example:sub"] = json!(["a", "b"]);
        let schema = SchemaManager::new(&db);
        for refused in [
            json!([statement, statement]),
            json!([denied]),
            json!([two_subjects]),
        ] {
            store(policy(refused)).await;
            let error = Migrator::down(&db, Some(1)).await.unwrap_err();
            assert!(matches!(error, sea_orm::DbErr::Migration(_)), "{error}");
            assert!(
                schema
                    .has_column("iam_roles", "assume_role_policy")
                    .await
                    .unwrap()
            );
            assert!(!schema.has_column("iam_roles", "issuer").await.unwrap());
        }
        // A single statement outside an array holds the same trust as one inside it.
        store(policy(statement.clone())).await;
        // Issuers with a path, keyed by host as the validator accepts and by full prefix as `up` writes.
        let with_path = [
            ("https://Issuer.example/realm", "issuer.example"),
            ("https://issuer.example/other", "issuer.example/other"),
            // `up` strips a lowercase scheme only, so an uppercase one stays in the key.
            ("HTTPS://issuer.example/upper", "HTTPS://issuer.example/upper"),
        ]
        .map(|(issuer, prefix)| (uuid::Uuid::now_v7(), issuer, prefix));
        for (id, issuer, prefix) in with_path {
            let mut keyed = statement.clone();
            keyed["Principal"]["Federated"] = json!(issuer);
            keyed["Condition"]["StringEquals"] = json!({
                format!("{prefix}:aud"): "audience",
                format!("{prefix}:sub"): "subject",
            });
            db.execute(&insert(
                "iam_roles",
                &[
                    "id",
                    "tenant_id",
                    "public_key_pem",
                    "policy",
                    "assume_role_policy",
                    "created_at",
                ],
                vec![
                    id.into(),
                    tenant.into(),
                    "key".into(),
                    "{}".into(),
                    policy(keyed).into(),
                    now.into(),
                ],
            ))
            .await
            .unwrap();
        }
        Migrator::down(&db, Some(1)).await.unwrap();
        let row = db
            .query_one(
                Query::select()
                    .columns(["issuer", "audience", "subject"].map(Alias::new))
                    .from(Alias::new("iam_workload_roles"))
                    .and_where(Expr::col(Alias::new("id")).eq(role)),
            )
            .await
            .unwrap()
            .unwrap();
        for (column, expected) in [
            ("issuer", "https://issuer.example"),
            ("audience", "audience"),
            ("subject", "subject"),
        ] {
            assert_eq!(row.try_get::<String>("", column).unwrap(), expected);
        }
        for (id, issuer, _) in with_path {
            let row = db
                .query_one(
                    Query::select()
                        .column(Alias::new("issuer"))
                        .from(Alias::new("iam_workload_roles"))
                        .and_where(Expr::col(Alias::new("id")).eq(id)),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.try_get::<String>("", "issuer").unwrap(), issuer);
        }
        db.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn vector_source_backfill_takes_only_vectors_the_assignment_produced() {
    on_throwaway_database(async |uri| {
        let db = migrate_through(uri, "m20261225_000038").await;
        let tenant = uuid::Uuid::now_v7();
        let now = chrono::Utc::now().fixed_offset();
        db.execute(&insert(
            "tenant_tenants",
            &["id", "created_at"],
            vec![tenant.into(), now.into()],
        ))
        .await
        .unwrap();
        // (stamped model, assigned model, expected source)
        let cases: [(Option<&str>, Option<&str>, Option<&str>); 4] = [
            (Some("own"), Some("own"), Some("https://own.example/v1")),
            (Some("deployed"), Some("own"), None),
            (Some("deployed"), None, None),
            (None, Some("own"), None),
        ];
        let mut workspaces = Vec::new();
        for (index, (stamped, assigned, expected)) in cases.into_iter().enumerate() {
            let workspace = uuid::Uuid::now_v7();
            let name = format!("workspace-{index}");
            db.execute(&insert(
                "workspace_workspaces",
                &[
                    "id",
                    "tenant_id",
                    "name",
                    "name_key",
                    "embedding_model",
                    "embedding_dimensions",
                    "created_at",
                ],
                vec![
                    workspace.into(),
                    tenant.into(),
                    name.clone().into(),
                    name.into(),
                    stamped.into(),
                    stamped.map(|_| 8).into(),
                    now.into(),
                ],
            ))
            .await
            .unwrap();
            if let Some(model) = assigned {
                db.execute(&insert(
                    "workspace_embedding_keys",
                    &[
                        "workspace_id",
                        "base_url",
                        "model",
                        "api_key",
                        "dimensions",
                        "created_at",
                        "updated_at",
                    ],
                    vec![
                        workspace.into(),
                        "https://own.example/v1".into(),
                        model.into(),
                        "key".into(),
                        8.into(),
                        now.into(),
                        now.into(),
                    ],
                ))
                .await
                .unwrap();
            }
            workspaces.push((workspace, expected));
        }
        let verify = async || {
            Migrator::up(&db, Some(1)).await.unwrap();
            for (workspace, expected) in &workspaces {
                let row = db
                    .query_one(
                        Query::select()
                            .column(Alias::new("embedding_source"))
                            .from(Alias::new("workspace_workspaces"))
                            .and_where(Expr::col(Alias::new("id")).eq(*workspace)),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                let source: Option<String> = row.try_get("", "embedding_source").unwrap();
                assert_eq!(source.as_deref(), *expected);
            }
        };
        verify().await;
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(
            !SchemaManager::new(&db)
                .has_column("workspace_workspaces", "embedding_source")
                .await
                .unwrap()
        );
        verify().await;
        db.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn stored_emails_are_normalized_unless_two_accounts_would_share_one() {
    on_throwaway_database(async |uri| {
        let db = migrate_through(uri, "m20261228_000040").await;
        let now = chrono::Utc::now().fixed_offset();
        let user = async |email: &str| {
            let id = uuid::Uuid::now_v7();
            db.execute(&insert(
                "user_users",
                &["id", "email", "password_hash", "created_at"],
                vec![id.into(), email.into(), "hash".into(), now.into()],
            ))
            .await
            .unwrap();
            id
        };
        let emails = async || {
            db.query_all(
                &Query::select()
                    .column(Alias::new("email"))
                    .from(Alias::new("user_users"))
                    .order_by(Alias::new("id"), sea_orm::Order::Asc)
                    .to_owned(),
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<String>("", "email").unwrap())
            .collect::<Vec<_>>()
        };

        user(" Älice@Example.com").await;
        let duplicate = user("älice@example.com").await;
        let error = Migrator::up(&db, None).await.unwrap_err();
        assert!(
            error.to_string().contains(&duplicate.to_string()),
            "{error}"
        );
        assert_eq!(emails().await[0], " Älice@Example.com");

        db.execute(
            &Query::delete()
                .from_table(Alias::new("user_users"))
                .and_where(Expr::col(Alias::new("id")).eq(duplicate))
                .to_owned(),
        )
        .await
        .unwrap();
        Migrator::up(&db, None).await.unwrap();
        assert_eq!(emails().await, ["älice@example.com"]);
    })
    .await;
}
