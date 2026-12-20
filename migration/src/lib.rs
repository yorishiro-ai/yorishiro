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
mod m20261219_000033_role_rename;
mod m20261219_000034_role_policy_attachments;
mod m20261219_000035_role_trust_policy;
mod m20261220_000036_user_web_session_fixed;
mod m20261220_000037_access_key_secret_material;
mod m20261220_000038_access_key_by_prefix;
mod m20261220_000039_access_key_session_token;
mod m20261220_000040_session_token_check;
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
            Box::new(m20261219_000033_role_rename::Migration),
            Box::new(m20261219_000034_role_policy_attachments::Migration),
            Box::new(m20261219_000035_role_trust_policy::Migration),
            Box::new(m20261220_000036_user_web_session_fixed::Migration),
            Box::new(m20261220_000037_access_key_secret_material::Migration),
            Box::new(m20261220_000038_access_key_by_prefix::Migration),
            Box::new(m20261220_000039_access_key_session_token::Migration),
            Box::new(m20261220_000040_session_token_check::Migration),
            // inject-above (do not remove this comment)
        ]
    }
}
