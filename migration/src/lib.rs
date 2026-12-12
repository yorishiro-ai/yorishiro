pub use sea_orm_migration::prelude::*;
mod helpers;
mod m20261020_000000_tenancy;
mod m20261020_000001_workspaces;
mod m20261020_000002_templates;
mod m20261020_000003_schemas;
mod m20261020_000004_access_keys;
mod m20261020_000005_entities;
mod m20261020_000006_entity_extras;
mod m20261020_000007_billing;
mod m20261020_000008_workspace_credentials;
mod m20261020_000009_operations;
mod m20261020_000010_workspace_schema_forks;
mod m20261020_000011_workspace_schema_fork_heads;
mod m20261020_000012_inference;
mod m20261020_000013_queue_jobs;
mod m20261020_000014_entity_embeddings;
mod m20261118_000015_iam;
mod m20261121_000016_workspace_list_rls;
mod m20261127_000017_api_events;
mod m20261203_000018_queue_operations;
mod m20261204_000019_credential_kind;
mod m20261204_000020_compute;
mod m20261207_000021_delete_path_indexes;
mod m20261207_000022_drop_prefix_indexes;
mod m20261209_000023_fork_source_latest;
mod m20261210_000024_drop_inference;
mod m20261211_000025_resource_tags;
mod m20261211_000026_embedding_results;
mod m20261211_000027_policy_name_key;
mod m20261211_000028_drop_name_columns;
mod m20261212_000029_template_titles;
mod m20261212_000030_schema_bodies;
mod m20261212_000031_schema_fork_references;
mod m20261212_000032_schema_version_integrity;
mod m20261212_000033_schema_version_counter;
mod m20261212_000034_entity_versioning;
mod m20261212_000035_workspace_fixed_names;
mod m20261212_000036_schema_fixed_names;
mod m20261212_000037_marketplace_schema_sources;
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Migrations::migrations()
    }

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
}

// Keeps the framework's migration execution without recursively entering our fence.
struct Migrations;

#[async_trait::async_trait]
impl MigratorTrait for Migrations {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261020_000000_tenancy::Migration),
            Box::new(m20261020_000001_workspaces::Migration),
            Box::new(m20261020_000002_templates::Migration),
            Box::new(m20261020_000003_schemas::Migration),
            Box::new(m20261020_000004_access_keys::Migration),
            Box::new(m20261020_000005_entities::Migration),
            Box::new(m20261020_000006_entity_extras::Migration),
            Box::new(m20261020_000007_billing::Migration),
            Box::new(m20261020_000008_workspace_credentials::Migration),
            Box::new(m20261020_000009_operations::Migration),
            Box::new(m20261020_000010_workspace_schema_forks::Migration),
            Box::new(m20261020_000011_workspace_schema_fork_heads::Migration),
            Box::new(m20261020_000012_inference::Migration),
            Box::new(m20261020_000013_queue_jobs::Migration),
            Box::new(m20261020_000014_entity_embeddings::Migration),
            Box::new(m20261118_000015_iam::Migration),
            Box::new(m20261121_000016_workspace_list_rls::Migration),
            Box::new(m20261127_000017_api_events::Migration),
            Box::new(m20261203_000018_queue_operations::Migration),
            Box::new(m20261204_000019_credential_kind::Migration),
            Box::new(m20261204_000020_compute::Migration),
            Box::new(m20261207_000021_delete_path_indexes::Migration),
            Box::new(m20261207_000022_drop_prefix_indexes::Migration),
            Box::new(m20261209_000023_fork_source_latest::Migration),
            Box::new(m20261210_000024_drop_inference::Migration),
            Box::new(m20261211_000025_resource_tags::Migration),
            Box::new(m20261211_000026_embedding_results::Migration),
            Box::new(m20261211_000027_policy_name_key::Migration),
            Box::new(m20261211_000028_drop_name_columns::Migration),
            Box::new(m20261212_000029_template_titles::Migration),
            Box::new(m20261212_000030_schema_bodies::Migration),
            Box::new(m20261212_000031_schema_fork_references::Migration),
            Box::new(m20261212_000032_schema_version_integrity::Migration),
            Box::new(m20261212_000033_schema_version_counter::Migration),
            Box::new(m20261212_000034_entity_versioning::Migration),
            Box::new(m20261212_000035_workspace_fixed_names::Migration),
            Box::new(m20261212_000036_schema_fixed_names::Migration),
            Box::new(m20261212_000037_marketplace_schema_sources::Migration),
            // inject-above (do not remove this comment)
        ]
    }
}
