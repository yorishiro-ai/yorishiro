//! Moves display names into the `Name` resource tag, makes policy names unique ignoring case, and separates template listing content from tags.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::entity::prelude::Uuid;
use sea_orm_migration::sea_orm::{DbBackend, Statement};

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const LEGACY_OFFICIAL_IDS: &[(&str, &str)] = &[
    ("general-notes", "22374310-21f5-4437-b28e-24b9763bcd19"),
    ("task-management", "22325f81-c85f-409b-8382-dcfb85a76860"),
    ("creative-writing", "8ec7e0e2-15cf-42d8-b7c3-3f6fbe5211be"),
    ("trpg-campaign", "5b02af01-5b00-4b20-81d2-a0c1d4c26e46"),
    ("game-dev-lore", "93081f7f-c2e2-4d8d-bd18-44d8498eda8f"),
    (
        "research-knowledge-base",
        "d18c21ca-6fff-43cd-8d73-e40b41aef396",
    ),
    ("worldbuilding", "12909a80-19e4-49d6-b566-e813d2874d21"),
    ("software-adr", "d523488c-1c14-4e4e-a03b-a7881e3752ff"),
];
const CONTENT_COLUMNS: &str = "categories, tenant_id, title, description, definition, locale, \
    visibility, author, fork_of, created_by, created_at, updated_at";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        move_names_into_tags(manager).await?;
        key_policy_names(manager).await?;
        retitle_templates(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "names moved into tags, case-insensitive policy names and template titles cannot be restored".into(),
        ))
    }
}

const TAGGED: [&str; 6] = [
    "user_users",
    "iam_groups",
    "tenant_tenants",
    "workspace_workspaces",
    "iam_policies",
    "access_keys",
];

async fn move_names_into_tags(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    for table in TAGGED {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new(table))
                    .add_column(
                        helpers::json_col(manager, Alias::new("resource_tags"))
                            .not_null()
                            .default("{}"),
                    )
                    .to_owned(),
            )
            .await?;
    }
    // The two backends use different JSON constructors for the one-time backfill.
    let tag = helpers::by_backend(
        manager,
        "jsonb_build_object('Name', {})",
        "json_object('Name', {})",
    );
    let sources = [
        ("user_users", "display_name"),
        ("tenant_tenants", "name"),
        ("workspace_workspaces", "name"),
        ("access_keys", "name"),
    ];
    for (table, column) in sources {
        manager
            .exec_stmt(
                Query::update()
                    .table(Alias::new(table))
                    .value(
                        Alias::new("resource_tags"),
                        Expr::cust(tag.replace("{}", column)),
                    )
                    .and_where(Expr::col(Alias::new(column)).is_not_null())
                    .to_owned(),
            )
            .await?;
    }
    manager
        .drop_index(
            Index::drop()
                .name("workspace_workspaces_tenant_id_name_key")
                .table(Alias::new("workspace_workspaces"))
                .to_owned(),
        )
        .await?;
    for (table, column) in sources {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new(table))
                    .drop_column(Alias::new(column))
                    .to_owned(),
            )
            .await?;
    }
    Ok(())
}

async fn key_policy_names(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let table = Alias::new("iam_policies");
    // SQLite cannot add a NOT NULL column without a default; the application always writes the key.
    manager
        .alter_table(
            Table::alter()
                .table(table.clone())
                .add_column(
                    ColumnDef::new(Alias::new("name_key"))
                        .text()
                        .not_null()
                        .default(""),
                )
                .to_owned(),
        )
        .await?;
    let fold_name = helpers::by_backend(manager, r#"lower(name COLLATE "C")"#, "lower(name)");
    manager
        .exec_stmt(
            Query::update()
                .table(table.clone())
                .value(Alias::new("name_key"), Expr::cust(fold_name))
                .to_owned(),
        )
        .await?;
    rename_colliding_policies(manager).await?;
    helpers::pg_only(
        manager,
        "ALTER TABLE iam_policies ALTER COLUMN name_key DROP DEFAULT",
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("uq_iam_policies_tenant_id_name_key")
                .table(table.clone())
                .col(Alias::new("tenant_id"))
                .col(Alias::new("name_key"))
                .unique()
                .to_owned(),
        )
        .await?;
    manager
        .drop_index(
            Index::drop()
                .name("uq_iam_policies_tenant_id_name")
                .table(table)
                .to_owned(),
        )
        .await
}

async fn rename_colliding_policies(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // Keep the oldest name in each collision and rename rows in place so policy versions and attachments keep their IDs.
    let db = manager.get_connection();
    let collisions = db
        .query_all_raw(Statement::from_string(
            manager.get_database_backend(),
            "SELECT id, tenant_id, name FROM (
                 SELECT id, tenant_id, name,
                        ROW_NUMBER() OVER (PARTITION BY tenant_id, name_key ORDER BY created_at, id) AS choice
                 FROM iam_policies
             ) AS ranked WHERE choice > 1 ORDER BY tenant_id, id",
        ))
        .await?;
    let table = Alias::new("iam_policies");
    for row in collisions {
        let id: Uuid = row.try_get("", "id")?;
        let tenant_id: Uuid = row.try_get("", "tenant_id")?;
        let old_name: String = row.try_get("", "name")?;
        let base = format!("policy-{}", id.simple());
        let mut name = base.clone();
        let mut suffix = 0_u64;
        loop {
            let existing = db
                .query_one(
                    Query::select()
                        .column(Alias::new("id"))
                        .from(table.clone())
                        .and_where(Expr::col(Alias::new("tenant_id")).eq(tenant_id))
                        .and_where(Expr::col(Alias::new("name_key")).eq(name.as_str()))
                        .limit(1),
                )
                .await?;
            if existing.is_none() {
                break;
            }
            suffix += 1;
            name = format!("{base}-{suffix}");
        }
        db.execute(
            Query::update()
                .table(table.clone())
                .value(Alias::new("name"), name.as_str())
                .value(Alias::new("name_key"), name.as_str())
                .and_where(Expr::col(Alias::new("id")).eq(id)),
        )
        .await?;
        tracing::warn!(%tenant_id, policy_id = %id, %old_name, new_name = %name, "renaming a policy with a conflicting case-insensitive name");
    }
    Ok(())
}

async fn retitle_templates(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    if manager.get_database_backend() == DbBackend::Sqlite {
        rebuild_sqlite(manager).await?;
    } else {
        for sql in [
            "ALTER TABLE template_templates DROP CONSTRAINT template_templates_tenant_id_name_key",
            "ALTER TABLE template_templates RENAME COLUMN name TO title",
            "ALTER TABLE template_templates RENAME COLUMN tags TO categories",
            "ALTER TABLE template_templates ADD COLUMN resource_tags JSONB NOT NULL DEFAULT '{}'",
        ] {
            db.execute_unprepared(sql).await?;
        }
    }
    for &(slug, id) in LEGACY_OFFICIAL_IDS {
        let id = Uuid::parse_str(id).map_err(|err| DbErr::Migration(err.to_string()))?;
        replace_official_id(manager, slug, id).await?;
    }
    Ok(())
}

async fn rebuild_sqlite(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    // SQLite cannot drop an inline UNIQUE. Save the referencing rows before DROP runs CASCADE and SET NULL.
    for sql in [
        "CREATE TEMP TABLE saved_templates AS SELECT *, tags AS categories, name AS title FROM template_templates",
        "CREATE TEMP TABLE saved_template_versions AS SELECT * FROM template_versions",
        "CREATE TEMP TABLE saved_template_reviews AS SELECT * FROM template_reviews",
        "CREATE TEMP TABLE saved_template_origins AS SELECT id, origin_template_id FROM schema_schemas WHERE origin_template_id IS NOT NULL",
        "DROP TABLE template_templates",
        "CREATE TABLE template_templates (
            id BLOB NOT NULL PRIMARY KEY,
            categories TEXT NOT NULL DEFAULT '[]',
            tenant_id BLOB NOT NULL REFERENCES tenant_tenants(id),
            title TEXT NOT NULL,
            description TEXT,
            definition TEXT NOT NULL,
            locale TEXT,
            visibility TEXT NOT NULL DEFAULT 'tenant' CHECK (visibility IN ('tenant', 'community')),
            author TEXT,
            fork_of BLOB REFERENCES template_templates(id) ON DELETE SET NULL,
            created_by BLOB REFERENCES user_users(id) ON DELETE SET NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            resource_tags TEXT NOT NULL DEFAULT '{}'
        )",
    ] {
        db.execute_unprepared(sql).await?;
    }
    db.execute_unprepared(&format!(
        "INSERT INTO template_templates (id, {CONTENT_COLUMNS}) SELECT id, {CONTENT_COLUMNS} FROM saved_templates"
    ))
    .await?;
    for sql in [
        "INSERT INTO template_versions SELECT * FROM saved_template_versions",
        "INSERT INTO template_reviews SELECT * FROM saved_template_reviews",
        "UPDATE schema_schemas SET origin_template_id = saved.origin_template_id FROM saved_template_origins saved WHERE schema_schemas.id = saved.id",
        "DROP TABLE saved_template_origins",
        "DROP TABLE saved_template_reviews",
        "DROP TABLE saved_template_versions",
        "DROP TABLE saved_templates",
    ] {
        db.execute_unprepared(sql).await?;
    }
    Ok(())
}

async fn replace_official_id(
    manager: &SchemaManager<'_>,
    slug: &str,
    new_id: Uuid,
) -> Result<(), DbErr> {
    let db = manager.get_connection();
    let table = Alias::new("template_templates");
    let id = Alias::new("id");
    let tenant_id = Uuid::nil();
    let mut lookup = Query::select();
    lookup
        .column(id.clone())
        .from(table.clone())
        .and_where(Expr::col(Alias::new("tenant_id")).eq(tenant_id))
        .and_where(Expr::col(Alias::new("title")).eq(slug));
    let Some(row) = db.query_one(&lookup).await? else {
        return Ok(());
    };
    let old_id: Uuid = row.try_get("", "id")?;
    let columns = CONTENT_COLUMNS
        .split(',')
        .map(|column| Alias::new(column.trim()));
    let mut copy = Query::select();
    copy.expr(Expr::val(new_id))
        .columns(columns.clone())
        .from(table.clone())
        .and_where(Expr::col(id.clone()).eq(old_id));
    db.execute(
        Query::insert()
            .into_table(table.clone())
            .columns(std::iter::once(id.clone()).chain(columns))
            .select_from(copy)
            .map_err(|err| DbErr::Migration(err.to_string()))?,
    )
    .await?;
    for (reference_table, column) in [
        ("template_templates", "fork_of"),
        ("template_versions", "template_id"),
        ("template_reviews", "template_id"),
        ("schema_schemas", "origin_template_id"),
    ] {
        db.execute(
            Query::update()
                .table(Alias::new(reference_table))
                .value(Alias::new(column), new_id)
                .and_where(Expr::col(Alias::new(column)).eq(old_id)),
        )
        .await?;
    }
    db.execute(
        Query::delete()
            .from_table(table)
            .and_where(Expr::col(id).eq(old_id)),
    )
    .await?;
    Ok(())
}
