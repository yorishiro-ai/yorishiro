//! Column and statement builders shared by the migrations.
//!
//! SQLite has no roles, RLS or SECURITY DEFINER functions.
//! `enable_rls_with_policy`, `grant` and `pg_only` no-op there, so a migration's PostgreSQL statements stay unbranched.
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DbBackend;

/// Forces every migration to run inside one transaction, on every backend.
/// SQLite does not run migrations inside a transaction by default, so a failed statement can leave a partially applied schema.
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches MigrationTrait::use_transaction so every migration delegates the same transaction policy"
)]
pub(super) const fn use_transaction() -> Option<bool> {
    Some(true)
}

/// The application supplies every ID, so there is no database default.
/// `SeaORM` binds `Uuid` as a 16-byte BLOB, so the SQLite column is BLOB too.
pub(super) fn uuid_pk(manager: &SchemaManager<'_>) -> ColumnDef {
    uuid_col(manager, "id").not_null().primary_key().clone()
}

/// The application stamps it (see `crate::db::stamped_created_at`).
pub(super) fn created_at(manager: &SchemaManager<'_>) -> ColumnDef {
    ts_tz_col(manager, "created_at").not_null().clone()
}

pub(super) fn timestamps(manager: &SchemaManager<'_>) -> [ColumnDef; 2] {
    [
        created_at(manager),
        ts_tz_col(manager, "updated_at").not_null().clone(),
    ]
}

/// Strict mode raises when the setting is missing.
/// Lenient mode (`lenient => true`) reads a missing setting as NULL, which matches nothing.
///
/// No-ops on SQLite, which is single-tenant.
pub(super) async fn enable_rls_with_policy(
    manager: &SchemaManager<'_>,
    table: &str,
    policy_name: &str,
    column: &str,
    setting: &str,
    lenient: bool,
) -> Result<(), DbErr> {
    if manager.get_database_backend() == DbBackend::Sqlite {
        return Ok(());
    }
    let condition = if lenient {
        format!("{column} = NULLIF(current_setting('{setting}', true), '')::uuid")
    } else {
        format!("{column} = current_setting('{setting}')::uuid")
    };
    manager
        .get_connection()
        .execute_unprepared(&format!(
            "ALTER TABLE {table} ENABLE ROW LEVEL SECURITY;
         CREATE POLICY {policy_name} ON {table} USING ({condition});"
        ))
        .await?;
    Ok(())
}

/// There is deliberately no schema-wide `GRANT ... ON ALL TABLES`, so a table stays ungranted unless a call names it.
///
/// No-ops on SQLite, which has no `yorishiro_app` role.
pub(super) async fn grant(
    manager: &SchemaManager<'_>,
    privileges: &str,
    table: &str,
) -> Result<(), DbErr> {
    if manager.get_database_backend() == DbBackend::Sqlite {
        return Ok(());
    }
    manager
        .get_connection()
        .execute_unprepared(&format!("GRANT {privileges} ON {table} TO yorishiro_app;"))
        .await?;
    Ok(())
}

/// For statements with no SQLite equivalent: roles, column-level GRANTs, `plpgsql` functions and triggers, GIN, HNSW and trigram indexes, partitions and pgvector DDL.
/// A CHECK that SQLite can express belongs in the table definition instead.
pub(super) async fn pg_only(manager: &SchemaManager<'_>, sql: &str) -> Result<(), DbErr> {
    if manager.get_database_backend() == DbBackend::Sqlite {
        return Ok(());
    }
    manager.get_connection().execute_unprepared(sql).await?;
    Ok(())
}

/// For the SQLite counterpart of a `pg_only` statement, such as the fork integrity triggers.
pub(super) async fn sqlite_only(manager: &SchemaManager<'_>, sql: &str) -> Result<(), DbErr> {
    if manager.get_database_backend() != DbBackend::Sqlite {
        return Ok(());
    }
    manager.get_connection().execute_unprepared(sql).await?;
    Ok(())
}

pub(super) fn uuid_col(manager: &SchemaManager<'_>, name: impl IntoIden) -> ColumnDef {
    let mut col = ColumnDef::new(name);
    if manager.get_database_backend() == DbBackend::Sqlite {
        col.blob();
    } else {
        col.uuid();
    }
    col.clone()
}

/// SQLite stores `TEXT` because the `jsonb_text` type `sea-query` emits is not a SQLite type.
pub(super) fn json_col(manager: &SchemaManager<'_>, name: impl IntoIden) -> ColumnDef {
    let mut col = ColumnDef::new(name);
    if manager.get_database_backend() == DbBackend::Sqlite {
        col.text();
    } else {
        col.json_binary();
    }
    col.clone()
}

/// SQLite stores `TEXT` for the same reason as `created_at`.
pub(super) fn ts_tz_col(manager: &SchemaManager<'_>, name: impl IntoIden) -> ColumnDef {
    let mut col = ColumnDef::new(name);
    if manager.get_database_backend() == DbBackend::Sqlite {
        col.text();
    } else {
        col.timestamp_with_time_zone();
    }
    col.clone()
}

pub(super) fn by_backend<T>(manager: &SchemaManager<'_>, postgres: T, sqlite: T) -> T {
    if manager.get_database_backend() == DbBackend::Sqlite {
        sqlite
    } else {
        postgres
    }
}

/// Every privilege a table the tenant role writes freely is granted.
pub(super) const CRUD: &str = "SELECT, INSERT, UPDATE, DELETE";

/// The `tenant_isolation` policy on `tenant_id`; see [`enable_rls_with_policy`] for `lenient`.
pub(super) async fn tenant_rls(
    manager: &SchemaManager<'_>,
    table: &str,
    lenient: bool,
) -> Result<(), DbErr> {
    let (policy, setting) = ("tenant_isolation", "app.current_tenant");
    enable_rls_with_policy(manager, table, policy, "tenant_id", setting, lenient).await
}

/// The `workspace_isolation` policy on `workspace_id`; see [`enable_rls_with_policy`] for `lenient`.
pub(super) async fn workspace_rls(
    manager: &SchemaManager<'_>,
    table: &str,
    lenient: bool,
) -> Result<(), DbErr> {
    let (policy, setting) = ("workspace_isolation", "app.current_workspace");
    enable_rls_with_policy(manager, table, policy, "workspace_id", setting, lenient).await
}

/// Lets the tenant role read the rows of every workspace named in `app.workspace_list`, within its own tenant.
pub(super) async fn workspace_list_policy(
    manager: &SchemaManager<'_>,
    table: &str,
) -> Result<(), DbErr> {
    pg_only(
        manager,
        &format!(
            "CREATE POLICY authorized_workspace_list ON {table} FOR SELECT TO yorishiro_app
             USING (workspace_id = ANY(NULLIF(current_setting('app.workspace_list', true), '')::uuid[])
             AND EXISTS (SELECT 1 FROM workspace_workspaces w WHERE w.id = {table}.workspace_id
                 AND w.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid));"
        ),
    )
    .await
}

/// Creates a function and leaves the tenant role as the only one besides its owner that may execute it.
pub(super) async fn tenant_role_function(
    manager: &SchemaManager<'_>,
    signature: &str,
    definition: &str,
) -> Result<(), DbErr> {
    pg_only(
        manager,
        &format!(
            "{definition};
             REVOKE ALL ON FUNCTION {signature} FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION {signature} TO yorishiro_app;"
        ),
    )
    .await
}

/// The foreign key `fk_{table}_{column}` to `target.id`.
pub(super) fn references(
    table: &'static str,
    column: &'static str,
    target: &'static str,
    on_delete: ForeignKeyAction,
) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .name(format!("fk_{table}_{column}"))
        .from(table, column)
        .to(target, "id")
        .on_delete(on_delete)
        .to_owned()
}

pub(super) async fn index(
    manager: &SchemaManager<'_>,
    name: &str,
    table: &'static str,
    columns: &[&'static str],
) -> Result<(), DbErr> {
    manager.create_index(index_on(name, table, columns)).await
}

pub(super) async fn unique_index(
    manager: &SchemaManager<'_>,
    name: &str,
    table: &'static str,
    columns: &[&'static str],
) -> Result<(), DbErr> {
    let mut index = index_on(name, table, columns);
    index.unique();
    manager.create_index(index).await
}

fn index_on(name: &str, table: &'static str, columns: &[&'static str]) -> IndexCreateStatement {
    let mut index = Index::create();
    index.name(name).table(table);
    for &column in columns {
        index.col(column);
    }
    index
}

/// A unique key that PostgreSQL holds as a table constraint and SQLite as a named index.
pub(super) async fn unique_key(
    manager: &SchemaManager<'_>,
    table: &str,
    postgres_name: &str,
    sqlite_name: &str,
    columns: &str,
) -> Result<(), DbErr> {
    pg_only(
        manager,
        &format!("ALTER TABLE {table} ADD CONSTRAINT {postgres_name} UNIQUE ({columns})"),
    )
    .await?;
    sqlite_only(
        manager,
        &format!("CREATE UNIQUE INDEX {sqlite_name} ON {table} ({columns})"),
    )
    .await
}
