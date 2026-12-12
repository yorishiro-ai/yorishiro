//! Separates template listing content from resource tags and replaces legacy official IDs.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DbBackend;
use sea_orm_migration::sea_orm::entity::prelude::Uuid;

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

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "template titles may repeat and legacy official IDs are no longer stored".into(),
        ))
    }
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
