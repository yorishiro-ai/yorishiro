//! Widens the template visibility check to `unlisted`, which the marketplace serves only on PostgreSQL.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite cannot drop a check constraint; the marketplace refuses `unlisted` there.
        // The check is unnamed, so it is found by its definition.
        helpers::pg_only(
            manager,
            "DO $$
             DECLARE constraint_name text;
             BEGIN
               SELECT conname INTO constraint_name
               FROM pg_constraint
               WHERE conrelid = 'template_templates'::regclass
                 AND contype = 'c'
                 AND pg_get_constraintdef(oid) LIKE '%visibility%';
               IF constraint_name IS NOT NULL THEN
                 EXECUTE format('ALTER TABLE template_templates DROP CONSTRAINT %I', constraint_name);
               END IF;
             END $$;
             ALTER TABLE template_templates
               ADD CONSTRAINT template_templates_visibility_check
               CHECK (visibility IN ('tenant', 'unlisted', 'community')) NOT VALID;
             ALTER TABLE template_templates VALIDATE CONSTRAINT template_templates_visibility_check;",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        helpers::pg_only(
            manager,
            "UPDATE template_templates SET visibility = 'tenant' WHERE visibility = 'unlisted';
             ALTER TABLE template_templates DROP CONSTRAINT template_templates_visibility_check;
             ALTER TABLE template_templates
               ADD CONSTRAINT template_templates_check
               CHECK (visibility IN ('tenant', 'community')) NOT VALID;
             ALTER TABLE template_templates VALIDATE CONSTRAINT template_templates_check;",
        )
        .await
    }
}
