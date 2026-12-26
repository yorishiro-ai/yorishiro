//! IAM roles: the rename of workload roles (`iam_workload_roles` to `iam_roles`, `access_keys.workload_role_id` to `role_id`),
//! the policies attached to a role, and the AWS-style trust policy that replaces the pinned issuer, audience and subject.
//!
//! The PostgreSQL foreign-key constraint keeps the name it was created with; it is an internal name that no code reads.
//! The trust-policy column stays nullable on both backends: SQLite cannot add a NOT NULL column with a computed backfill, and the model refuses a role without one.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::prelude::{Json, Uuid};

use super::helpers::{
    by_backend, created_at, enable_rls_with_policy, grant, json_col, use_transaction, uuid_col,
    uuid_pk,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const MUTABLE: &str = "SELECT, INSERT, UPDATE, DELETE";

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

/// The legacy `(issuer, audience, subject)` of a trust policy, or `None` when those columns cannot hold it.
/// They hold one `Allow` statement for one issuer, audience and subject, and nothing else.
fn legacy_columns(policy: &Json) -> Option<[String; 3]> {
    fn one(value: &Json) -> Option<&Json> {
        match value.as_array() {
            Some(values) if values.len() == 1 => values.first(),
            Some(_) => None,
            None => Some(value),
        }
    }
    fn fields<'a, const N: usize>(value: &'a Json, keys: [&str; N]) -> Option<[&'a Json; N]> {
        let object = value.as_object()?;
        if object.len() != N {
            return None;
        }
        let mut found = [value; N];
        for (slot, key) in found.iter_mut().zip(keys) {
            *slot = object.get(key)?;
        }
        Some(found)
    }
    let [version, statements] = fields(policy, ["Version", "Statement"])?;
    let [effect, principal, action, condition] = fields(
        one(statements)?,
        ["Effect", "Principal", "Action", "Condition"],
    )?;
    let [federated] = fields(principal, ["Federated"])?;
    let [equals] = fields(condition, ["StringEquals"])?;
    let issuer = one(federated)?.as_str()?;
    // A key names the issuer's host, as the role validator requires, or what `up` writes:
    // everything after a lowercase scheme, or the whole issuer when the scheme is not lowercase.
    let rest = issuer.split_once("://").map_or(issuer, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or(rest);
    let equals = equals.as_object().filter(|keys| keys.len() == 2)?;
    let claim = |name: &str| {
        equals.iter().find_map(|(key, value)| {
            let (prefix, found) = key.rsplit_once(':')?;
            (found == name
                && [host, rest, issuer]
                    .iter()
                    .any(|accepted| prefix.eq_ignore_ascii_case(accepted)))
            .then_some(value)
        })
    };
    let (audience, subject) = (claim("aud")?, claim("sub")?);
    (version.as_str() == Some("2012-10-17")
        && effect.as_str() == Some("Allow")
        && one(action)?.as_str() == Some("sts:AssumeRoleWithWebIdentity"))
    .then_some(())?;
    Some([
        issuer.to_owned(),
        one(audience)?.as_str()?.to_owned(),
        one(subject)?.as_str()?.to_owned(),
    ])
}

/// Reads every trust policy as legacy columns.
/// The caller has already locked the table, so no role can appear after this read, and an error rolls its changes back.
async fn legacy_roles(manager: &SchemaManager<'_>) -> Result<Vec<(Uuid, [String; 3])>, DbErr> {
    let select = Query::select()
        .columns([Alias::new("id"), Alias::new("assume_role_policy")])
        .from(Alias::new("iam_roles"))
        .and_where(Expr::col(Alias::new("assume_role_policy")).is_not_null())
        .to_owned();
    let mut roles = Vec::new();
    for row in manager.get_connection().query_all(&select).await? {
        let id: Uuid = row.try_get("", "id")?;
        let policy: Json = row.try_get("", "assume_role_policy")?;
        let columns = legacy_columns(&policy).ok_or_else(|| {
            DbErr::Migration(format!(
                "the trust policy of role {id} cannot be represented by the legacy issuer, audience and subject columns"
            ))
        })?;
        roles.push((id, columns));
    }
    Ok(roles)
}

#[expect(
    clippy::too_many_lines,
    reason = "one unshipped migration consolidates the IAM role rename, its policy attachments and its trust policy"
)]
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut rename = Table::rename();
        rename.table(Alias::new("iam_workload_roles"), Alias::new("iam_roles"));
        manager.exec_stmt(rename).await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .rename_column(Alias::new("workload_role_id"), Alias::new("role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_access_keys_role")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("iam_role_policy_attachments"))
                    .col(uuid_pk(manager))
                    .col(uuid_col(manager, Alias::new("tenant_id")).not_null())
                    .col(uuid_col(manager, Alias::new("role_id")).not_null())
                    .col(uuid_col(manager, Alias::new("policy_id")).not_null())
                    .col(created_at(manager))
                    .foreign_key(
                        ForeignKey::create()
                            .from_tbl(Alias::new("iam_role_policy_attachments"))
                            .from_col(Alias::new("tenant_id"))
                            .to_tbl(Alias::new("tenant_tenants"))
                            .to_col(Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from_tbl(Alias::new("iam_role_policy_attachments"))
                            .from_col(Alias::new("role_id"))
                            .to_tbl(Alias::new("iam_roles"))
                            .to_col(Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_iam_role_policy_attachments_subjects")
                    .table(Alias::new("iam_role_policy_attachments"))
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("role_id"))
                    .col(Alias::new("policy_id"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_iam_role_policy_attachments_reverse")
                    .table(Alias::new("iam_role_policy_attachments"))
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("policy_id"))
                    .to_owned(),
            )
            .await?;
        enable_rls_with_policy(
            manager,
            "iam_role_policy_attachments",
            "tenant_isolation",
            "tenant_id",
            "app.current_tenant",
            false,
        )
        .await?;
        grant(manager, MUTABLE, "iam_role_policy_attachments").await?;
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
        // Adding the columns locked the table until commit.
        for (id, [issuer, audience, subject]) in legacy_roles(manager).await? {
            let restore = Query::update()
                .table(Alias::new("iam_roles"))
                .value(Alias::new("issuer"), issuer)
                .value(Alias::new("audience"), audience)
                .value(Alias::new("subject"), subject)
                .and_where(Expr::col(Alias::new("id")).eq(id))
                .to_owned();
            manager.get_connection().execute(&restore).await?;
        }
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("iam_roles"))
                    .drop_column(Alias::new("assume_role_policy"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("iam_role_policy_attachments"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("idx_access_keys_role")
                    .table(Alias::new("access_keys"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .rename_column(Alias::new("role_id"), Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await?;
        let mut rename = Table::rename();
        rename.table(Alias::new("iam_roles"), Alias::new("iam_workload_roles"));
        manager.exec_stmt(rename).await
    }
}
