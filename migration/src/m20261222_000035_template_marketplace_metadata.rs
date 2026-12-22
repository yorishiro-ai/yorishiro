//! Template marketplace metadata: the widened visibility check (`unlisted`, PostgreSQL only)
//! and the listing description and tags that are separate from the library item's own.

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
        .await?;
        let description = ColumnDef::new(Alias::new("listing_description"))
            .text()
            .to_owned();
        let tags = helpers::json_col(manager, Alias::new("listing_tags"));
        for column in [description, tags] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("template_templates"))
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in ["listing_description", "listing_tags"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("template_templates"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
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
