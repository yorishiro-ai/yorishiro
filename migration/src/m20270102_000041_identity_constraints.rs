//! Emails are unique ignoring case, and both ends of a relation belong to its workspace.
//!
//! Two accounts whose emails differ only in case stop this migration with a duplicate key, and nothing is changed.
//! Which of them to keep is the operator's decision, so neither is merged or renamed here.

use sea_orm_migration::{prelude::*, sea_orm::DbBackend};

use super::helpers::use_transaction;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const ENDS: [&str; 2] = ["source_id", "target_id"];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE UNIQUE INDEX uq_user_users_lower_email ON user_users (lower(email));
                 CREATE UNIQUE INDEX uq_entity_entities_workspace_id_id
                     ON entity_entities (workspace_id, id);",
            )
            .await?;
        constrain_relation_ends(manager, true).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        constrain_relation_ends(manager, false).await?;
        manager
            .get_connection()
            .execute_unprepared(
                "DROP INDEX uq_entity_entities_workspace_id_id;
                 DROP INDEX uq_user_users_lower_email;",
            )
            .await?;
        Ok(())
    }
}

async fn constrain_relation_ends(
    manager: &SchemaManager<'_>,
    composite: bool,
) -> Result<(), DbErr> {
    let db = manager.get_connection();
    if manager.get_database_backend() == DbBackend::Postgres {
        for end in ENDS {
            let (from, to) = if composite {
                (format!("workspace_id, {end}"), "workspace_id, id")
            } else {
                (end.to_owned(), "id")
            };
            db.execute_unprepared(&format!(
                "ALTER TABLE entity_relations DROP CONSTRAINT fk_entity_relations_{end};
                 ALTER TABLE entity_relations ADD CONSTRAINT fk_entity_relations_{end}
                 FOREIGN KEY ({from}) REFERENCES entity_entities ({to}) ON DELETE CASCADE;"
            ))
            .await?;
        }
        return Ok(());
    }

    // SQLite cannot alter a foreign key, and this one does not change how rows are stored.
    db.execute_unprepared("PRAGMA writable_schema = ON").await?;
    let mut edited = Ok(());
    for end in ENDS {
        let single = format!(r#"FOREIGN KEY ("{end}") REFERENCES "entity_entities" ("id")"#);
        let pair = format!(
            r#"FOREIGN KEY ("workspace_id", "{end}") REFERENCES "entity_entities" ("workspace_id", "id")"#
        );
        let (from, to) = if composite {
            (single, pair)
        } else {
            (pair, single)
        };
        edited = db
            .execute_unprepared(&format!(
                "UPDATE sqlite_schema SET sql = replace(sql, '{from}', '{to}')
                 WHERE type = 'table' AND name = 'entity_relations' AND instr(sql, '{from}') > 0"
            ))
            .await
            .and_then(|result| {
                if result.rows_affected() == 1 {
                    Ok(())
                } else {
                    Err(DbErr::Migration(format!(
                        "entity_relations foreign key on {end} not found or changed"
                    )))
                }
            });
        if edited.is_err() {
            break;
        }
    }
    db.execute_unprepared("PRAGMA writable_schema = RESET")
        .await?;
    edited
}
