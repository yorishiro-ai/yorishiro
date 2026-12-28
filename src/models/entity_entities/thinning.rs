//! What a rewrite of a record, such as a summary, would lose, named field by field before it is written.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{EntityProvenance, EntityRecord};
use crate::error::YorishiroError;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct Thinning {
    pub entity_id: Uuid,
    /// The record the draft was compared with.
    pub compared_updated_at: DateTime<Utc>,
    /// Fields the draft drops or empties; data fields are `data.<name>`.
    pub lost: Vec<String>,
    /// Text or lists that are shorter in the draft.
    pub shortened: Vec<String>,
    /// Other fields whose value differs.
    pub changed: Vec<String>,
}

pub(crate) async fn compare_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: crate::models::access_keys::AuthContext,
    entity_id: Uuid,
    data: Map<String, Value>,
    provenance: Option<EntityProvenance>,
) -> Result<Thinning, YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    WorkspaceSession::read(
        ctx,
        actor,
        WorkspaceTarget::Entity(entity_id),
        Action::GetEntity,
        async |session| {
            let record = super::get(session.txn(), session.workspace_id()?, entity_id).await?;
            Ok(compare(&record, &data, provenance.as_ref()))
        },
    )
    .await
}

/// `provenance` omitted means the write would keep the stored one, so nothing of it is lost.
fn compare(
    record: &EntityRecord,
    data: &Map<String, Value>,
    provenance: Option<&EntityProvenance>,
) -> Thinning {
    let mut thinning = Thinning {
        entity_id: record.id,
        compared_updated_at: record.updated_at,
        lost: Vec::new(),
        shortened: Vec::new(),
        changed: Vec::new(),
    };
    if let Some(before) = record.data.as_object() {
        for (field, before) in before {
            thinning.field(&format!("data.{field}"), before, data.get(field));
        }
    }
    if let Some((before, after)) = record.provenance.as_ref().zip(provenance) {
        let after = serde_json::to_value(after).unwrap_or_default();
        if let Ok(Value::Object(before)) = serde_json::to_value(before) {
            for (field, before) in &before {
                thinning.field(&format!("provenance.{field}"), before, after.get(field));
            }
        }
    }
    thinning
}

fn size(value: &Value) -> Option<usize> {
    match value {
        Value::String(text) => Some(text.chars().count()),
        Value::Array(entries) => Some(entries.len()),
        Value::Object(fields) => Some(fields.len()),
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

impl Thinning {
    fn field(&mut self, name: &str, before: &Value, after: Option<&Value>) {
        let empty = |value: &Value| value.is_null() || size(value) == Some(0);
        if empty(before) || after == Some(before) {
            return;
        }
        let list = match after {
            None => &mut self.lost,
            Some(after) if empty(after) => &mut self.lost,
            Some(after)
                if size(after)
                    .zip(size(before))
                    .is_some_and(|(after, before)| after < before) =>
            {
                &mut self.shortened
            }
            Some(_) => &mut self.changed,
        };
        list.push(name.to_owned());
    }
}
