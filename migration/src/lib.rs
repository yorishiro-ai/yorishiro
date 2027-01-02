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
mod m20261211_000025_names_and_tags;
mod m20261211_000026_embedding_results;
mod m20261212_000027_schema_identity;
mod m20261212_000028_entity_versioning;
mod m20261212_000029_marketplace_schema_sources;
mod m20261215_000030_schema_name_lookup;
mod m20261217_000031_session_credentials;
mod m20261218_000032_memory_provenance;
mod m20261222_000033_iam_roles;
mod m20261222_000034_auth_credentials;
mod m20261222_000035_template_marketplace_metadata;
mod m20261223_000036_entity_evidence;
mod m20261225_000037_schema_trials;
mod m20261225_000038_entity_retention;
mod m20261227_000039_embedding_vector_source;
mod m20261228_000040_version_list_and_scene_arrivals;
mod m20270102_000041_identity_constraints;
mod m20270102_000042_resource_policy_and_unversioned;
mod m20270102_000043_tenant_identity_providers;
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
            Box::new(m20261211_000025_names_and_tags::Migration),
            Box::new(m20261211_000026_embedding_results::Migration),
            Box::new(m20261212_000027_schema_identity::Migration),
            Box::new(m20261212_000028_entity_versioning::Migration),
            Box::new(m20261212_000029_marketplace_schema_sources::Migration),
            Box::new(m20261215_000030_schema_name_lookup::Migration),
            Box::new(m20261217_000031_session_credentials::Migration),
            Box::new(m20261218_000032_memory_provenance::Migration),
            Box::new(m20261222_000033_iam_roles::Migration),
            Box::new(m20261222_000034_auth_credentials::Migration),
            Box::new(m20261222_000035_template_marketplace_metadata::Migration),
            Box::new(m20261223_000036_entity_evidence::Migration),
            Box::new(m20261225_000037_schema_trials::Migration),
            Box::new(m20261225_000038_entity_retention::Migration),
            Box::new(m20261227_000039_embedding_vector_source::Migration),
            Box::new(m20261228_000040_version_list_and_scene_arrivals::Migration),
            Box::new(m20270102_000041_identity_constraints::Migration),
            Box::new(m20270102_000042_resource_policy_and_unversioned::Migration),
            Box::new(m20270102_000043_tenant_identity_providers::Migration),
            // inject-above (do not remove this comment)
        ]
    }
}
