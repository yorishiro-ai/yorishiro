//! Replaces an IAM role's pinned issuer, audience and subject with an AWS-style
//! trust policy document.
//!
//! The column stays nullable on both backends: SQLite cannot add a NOT NULL
//! column with a computed backfill, and the model refuses a role without one.

use sea_orm_migration::prelude::*;

use super::helpers::{by_backend, json_col, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const POSTGRES_BACKFILL: &str = r"
UPDATE iam_roles SET assume_role_policy = jsonb_build_object(
  'Version', '2012-10-17',
  'Statement', jsonb_build_array(jsonb_build_object(
    'Effect', 'Allow',
    'Principal', jsonb_build_object('Federated', issuer),
    'Action', 'sts:AssumeRoleWithWebIdentity',
    'Condition', jsonb_build_object('StringEquals', jsonb_build_object(
      regexp_replace(issuer, '^https?://', '') || ':aud', audience,
      regexp_replace(issuer, '^https?://', '') || ':sub', subject
    ))
  ))
)";

const SQLITE_BACKFILL: &str = r"
UPDATE iam_roles SET assume_role_policy = json_object(
  'Version', '2012-10-17',
  'Statement', json_array(json_object(
    'Effect', 'Allow',
    'Principal', json_object('Federated', issuer),
    'Action', 'sts:AssumeRoleWithWebIdentity',
    'Condition', json_object('StringEquals', json_object(
      replace(replace(issuer, 'https://', ''), 'http://', '') || ':aud', audience,
      replace(replace(issuer, 'https://', ''), 'http://', '') || ':sub', subject
    ))
  ))
)";

const POSTGRES_RESTORE: &str = r"
UPDATE iam_roles SET
  issuer = assume_role_policy #>> '{Statement,0,Principal,Federated}',
  audience = (SELECT value FROM jsonb_each_text(assume_role_policy #> '{Statement,0,Condition,StringEquals}') WHERE key LIKE '%:aud' LIMIT 1),
  subject = (SELECT value FROM jsonb_each_text(assume_role_policy #> '{Statement,0,Condition,StringEquals}') WHERE key LIKE '%:sub' LIMIT 1)
WHERE assume_role_policy IS NOT NULL";

const SQLITE_RESTORE: &str = r"
UPDATE iam_roles SET
  issuer = json_extract(assume_role_policy, '$.Statement[0].Principal.Federated'),
  audience = (SELECT value FROM json_each(json_extract(assume_role_policy, '$.Statement[0].Condition.StringEquals')) WHERE key LIKE '%:aud' LIMIT 1),
  subject = (SELECT value FROM json_each(json_extract(assume_role_policy, '$.Statement[0].Condition.StringEquals')) WHERE key LIKE '%:sub' LIMIT 1)
WHERE assume_role_policy IS NOT NULL";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("iam_roles"))
                    .add_column(json_col(manager, Alias::new("assume_role_policy")))
                    .to_owned(),
            )
            .await?;
        manager
            .get_connection()
            .execute_unprepared(by_backend(manager, POSTGRES_BACKFILL, SQLITE_BACKFILL))
            .await?;
        for column in ["issuer", "audience", "subject"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("iam_roles"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in ["issuer", "audience", "subject"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("iam_roles"))
                        .add_column(ColumnDef::new(Alias::new(column)).text())
                        .to_owned(),
                )
                .await?;
        }
        manager
            .get_connection()
            .execute_unprepared(by_backend(manager, POSTGRES_RESTORE, SQLITE_RESTORE))
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("iam_roles"))
                    .drop_column(Alias::new("assume_role_policy"))
                    .to_owned(),
            )
            .await
    }
}
