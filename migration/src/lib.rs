pub use sea_orm_migration::prelude::*;
use sea_orm_migration::seaql_migrations;
mod helpers;
mod m20261219_000000_tenancy;
mod m20261219_000001_workspaces;
mod m20261219_000002_iam;
mod m20261219_000003_schemas;
mod m20261219_000004_entities;
mod m20261219_000005_operations;
mod m20261219_000006_compute;
mod m20261222_000033_iam_roles;
mod m20261222_000034_auth_credentials;
mod m20261222_000035_template_marketplace_metadata;
mod m20261223_000036_entity_evidence;
mod m20261225_000037_schema_trials;
mod m20261225_000038_entity_retention;
/// The first baseline migration; every applied version that sorts before it belongs to the history the baseline replaced.
const BASELINE_START: &str = "m20261219_000000_tenancy";
/// Where the baseline sorts before; later migrations are not part of it.
const BASELINE_END: &str = "m20261222";
/// The last migration of the replaced history.
const LAST_REPLACED: &str = "m20261218_000032_memory_provenance";
/// The published release whose migrations end with [`LAST_REPLACED`], and the version it reports.
const LAST_REPLACED_RELEASE: &str = "20261219-1, which reports version `0.100.0 (20261219-1)`";

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Migrations::migrations()
    }

    /// `SeaORM` does not serialize concurrent `up` calls: two processes that start together both try to create `seaql_migrations`, and one fails.
    /// Every start path that migrates, `start` and `start --worker`, runs through this fence, so one process applies the migrations and the rest see them applied.
    async fn up<'c, C>(db: C, steps: Option<u32>) -> Result<(), DbErr>
    where
        C: IntoSchemaManagerConnection<'c>,
    {
        use sea_orm_migration::sea_orm::{
            DbBackend, SqliteTransactionMode, TransactionOptions, TransactionTrait,
        };

        let db = db.into_database_executor();
        let applied = async {
            // The fence and migrations use one transaction, including through transaction-pooling proxies.
            let txn = db
                .begin_with_options(TransactionOptions {
                    sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                    ..Default::default()
                })
                .await?;
            if txn.get_database_backend() == DbBackend::Postgres {
                txn.execute_unprepared(
                    "SELECT pg_advisory_xact_lock(hashtextextended('yorishiro:boot-migrations', 0))",
                )
                .await?;
            }
            adopt_replaced_history(&txn).await?;
            Migrations::up(&txn, steps).await?;
            txn.commit().await
        }
        .await;
        if let Err(error) = &applied {
            // Startup then stops; without this line the only trace is the process's last error, which names no cause.
            // The logger passes only the application's own targets and a few framework ones, so the target is spelled out.
            tracing::error!(target: "yorishiro::migration", %error, "database migration failed and was rolled back, so the schema is unchanged; fix the cause and restart");
        }
        applied
    }

    /// The framework reports a replaced version as a missing migration file, so say what to do instead.
    async fn status<C>(db: &C) -> Result<(), DbErr>
    where
        C: ConnectionTrait,
    {
        if replaced_history(db).await?.is_some() {
            let applied = Migrations::get_migration_models(db).await?;
            let pending: Vec<String> = Migrations::migrations()
                .iter()
                .map(|migration| migration.name().to_owned())
                .filter(|name| name.as_str() >= BASELINE_END)
                .filter(|name| applied.iter().all(|model| &model.version != name))
                .collect();
            tracing::warn!(target: "yorishiro::migration", ?pending, "this database records the migration history the baseline replaced; `db migrate` adopts it and then applies the pending migrations");
            return Ok(());
        }
        Migrations::status(db).await
    }
}

/// The time the replaced history was completed, if this database still records it.
/// A history that stops short of its last migration cannot be upgraded here and is an error.
async fn replaced_history<C: ConnectionTrait>(db: &C) -> Result<Option<i64>, DbErr> {
    let applied = Migrations::get_migration_models(db).await?;
    let mut replaced = applied
        .iter()
        .filter(|model| model.version.as_str() < BASELINE_START)
        .peekable();
    if replaced.peek().is_none() {
        return Ok(None);
    }
    replaced
        .find(|model| model.version == LAST_REPLACED)
        .map(|model| Some(model.applied_at))
        .ok_or_else(|| {
            DbErr::Migration(format!(
                "this database stops before migration {LAST_REPLACED} and this build cannot upgrade it; first upgrade to the published release {LAST_REPLACED_RELEASE}, let it migrate the database, then upgrade to this build"
            ))
        })
}

/// Records the baseline as applied in place of the history it replaces, whose schema it equals.
/// It runs inside the boot fence, so one process rewrites the rows and the others find them rewritten.
async fn adopt_replaced_history<C: ConnectionTrait>(db: &C) -> Result<(), DbErr> {
    let Some(applied_at) = replaced_history(db).await? else {
        return Ok(());
    };
    db.execute(
        &Query::delete()
            .from_table(seaql_migrations::Entity)
            .and_where(Expr::col(seaql_migrations::Column::Version).lt(BASELINE_START))
            .to_owned(),
    )
    .await?;
    let mut insert = Query::insert()
        .into_table(seaql_migrations::Entity)
        .columns([
            seaql_migrations::Column::Version,
            seaql_migrations::Column::AppliedAt,
        ])
        .to_owned();
    for migration in Migrations::migrations() {
        if migration.name() < BASELINE_END {
            insert.values_panic([migration.name().into(), applied_at.into()]);
        }
    }
    db.execute(&insert).await?;
    tracing::info!(target: "yorishiro::migration", "adopted the migration history as the baseline");
    Ok(())
}

// Keeps the framework's migration execution without recursively entering our fence.
struct Migrations;

#[async_trait::async_trait]
impl MigratorTrait for Migrations {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261219_000000_tenancy::Migration),
            Box::new(m20261219_000001_workspaces::Migration),
            Box::new(m20261219_000002_iam::Migration),
            Box::new(m20261219_000003_schemas::Migration),
            Box::new(m20261219_000004_entities::Migration),
            Box::new(m20261219_000005_operations::Migration),
            Box::new(m20261219_000006_compute::Migration),
            Box::new(m20261222_000033_iam_roles::Migration),
            Box::new(m20261222_000034_auth_credentials::Migration),
            Box::new(m20261222_000035_template_marketplace_metadata::Migration),
            Box::new(m20261223_000036_entity_evidence::Migration),
            Box::new(m20261225_000037_schema_trials::Migration),
            Box::new(m20261225_000038_entity_retention::Migration),
            // inject-above (do not remove this comment)
        ]
    }
}
