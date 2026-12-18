//! JSON Lines export of a workspace's schemas, entities and relations, bounded in size and record count.

use std::io::{self, Write};

use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::{entity_entities, entity_relations, schema_schemas};

use super::{EntityRecord, ExportRecord, ExportedSchema, MAX_JSONL_BYTES, MAX_JSONL_MIB};

pub(crate) const MAX_EXPORT_RECORDS: usize = 10_000;
const PAGE_SIZE: u64 = 64;

/// Reads bounded pages and writes schemas before their references.
pub(crate) async fn export_jsonl(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<String, YorishiroError> {
    use crate::models::_entities::{
        entity_entities as entities, entity_relations as relations, schema_bodies,
        schema_schemas as schemas,
    };

    let schema_body_name = schema_bodies::Entity::find()
        .filter(schema_bodies::Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?
        .map(|body| body.name);
    let mut output = ExportBuffer::default();
    let mut schema_pages = schema_schemas::Entity::find()
        .filter(schemas::Column::WorkspaceId.eq(workspace_id))
        .cursor_by((schemas::Column::Version, schemas::Column::Id));
    schema_pages.first(PAGE_SIZE);
    loop {
        let rows = schema_pages.all(conn).await.internal()?;
        let Some(last) = rows.last() else { break };
        let next = (last.version, last.id);
        for row in rows {
            output.append(&ExportRecord::Schema(ExportedSchema {
                record: row.try_into()?,
                schema_body_name: schema_body_name.clone(),
            }))?;
        }
        schema_pages.after(next);
    }
    let mut entity_pages = entity_entities::Entity::find()
        .filter(entities::Column::WorkspaceId.eq(workspace_id))
        .filter(entities::Column::DeletedAt.is_null())
        .cursor_by(entities::Column::Id)
        .into_model::<EntityRecord>();
    entity_pages.first(PAGE_SIZE);
    loop {
        let rows = entity_pages.all(conn).await.internal()?;
        let Some(last) = rows.last() else { break };
        let next = last.id;
        for row in rows {
            output.append(&ExportRecord::Entity(row))?;
        }
        entity_pages.after(next);
    }
    let mut relation_pages = entity_relations::Entity::find()
        .filter(relations::Column::WorkspaceId.eq(workspace_id))
        .cursor_by(relations::Column::Id);
    relation_pages.first(PAGE_SIZE);
    loop {
        let rows = relation_pages.all(conn).await.internal()?;
        let Some(last) = rows.last() else { break };
        let next = last.id;
        let records = entity_relations::records_for_export(conn, workspace_id, rows).await?;
        for record in records {
            output.append(&ExportRecord::Relation(record))?;
        }
        relation_pages.after(next);
    }
    String::from_utf8(output.bytes).internal()
}

#[derive(Default)]
struct ExportBuffer {
    bytes: Vec<u8>,
    records: usize,
}

impl ExportBuffer {
    fn append(&mut self, record: &ExportRecord) -> Result<(), YorishiroError> {
        if self.records == MAX_EXPORT_RECORDS {
            return Err(export_too_large());
        }
        if let Err(error) = serde_json::to_writer(&mut *self, record) {
            return if error.is_io() {
                Err(export_too_large())
            } else {
                Err(error).internal()
            };
        }
        self.write_all(b"\n").map_err(|_| export_too_large())?;
        self.records += 1;
        Ok(())
    }
}

impl Write for ExportBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_JSONL_BYTES.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("export byte limit reached"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn export_too_large() -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: format!(
            "workspace export exceeds the limit of {MAX_JSONL_MIB} MiB or {MAX_EXPORT_RECORDS} records"
        ),
        details: vec![],
        hint: "use the paginated schema, entity and relation list APIs for larger workspaces"
            .into(),
    }
}

/// Opens the caller's read session and exports the workspace as JSON Lines.
pub(crate) async fn export_jsonl_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
) -> Result<String, YorishiroError> {
    crate::models::iam::session::WorkspaceSession::snapshot_read(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::Permission(
            crate::models::iam::policy::Action::ExportWorkspace,
        ),
        crate::models::iam::policy::Action::ExportWorkspace,
        async |session| export_jsonl(session.txn(), session.workspace_id()?).await,
    )
    .await
}
