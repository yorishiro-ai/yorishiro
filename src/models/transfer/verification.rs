//! Entity payload verification for a database cutover.

use std::collections::BTreeMap;

use aws_lc_rs::digest::{Context, SHA256};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, ExprTrait};
use sea_orm::{
    AccessMode, ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, IsolationLevel,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::entity_entities::{Column, Entity};
use crate::models::system_maintenance::{self, MaintenanceMode};

const PAGE_SIZE: u64 = 256;

#[derive(FromQueryResult, Serialize)]
struct EntityAttributes {
    id: Uuid,
    workspace_id: Uuid,
    schema_id: Uuid,
    schema_version: i32,
    entity_type: String,
    // PostgreSQL stores timestamps to microsecond precision.
    #[serde(with = "chrono::serde::ts_microseconds")]
    created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_microseconds")]
    updated_at: DateTime<Utc>,
    created_by: Option<Uuid>,
    updated_by: Option<Uuid>,
    #[serde(skip)]
    data: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EntityManifest {
    version: u32,
    sha256_by_entity_id: BTreeMap<Uuid, String>,
}

#[derive(Serialize)]
pub(crate) struct EntityDifferences {
    missing: Vec<Uuid>,
    extra: Vec<Uuid>,
    mismatched: Vec<Uuid>,
}

impl EntityManifest {
    /// Reads deployment-wide data from a quiescent database through the identity connection.
    pub(crate) async fn read(db: &DatabaseConnection) -> Result<Self, YorishiroError> {
        let txn = if crate::db::is_sqlite(db) {
            db.begin().await.internal()?
        } else {
            db.begin_with_config(
                Some(IsolationLevel::RepeatableRead),
                Some(AccessMode::ReadOnly),
            )
            .await
            .internal()?
        };
        if system_maintenance::get(&txn).await?.mode != MaintenanceMode::FullLock {
            return Err(YorishiroError::Conflict {
                message: "enter full_lock maintenance before verifying a cutover".into(),
            });
        }
        let mut sha256_by_entity_id = BTreeMap::new();
        let mut cursor = None;
        loop {
            let mut query = Entity::find()
                .select_only()
                .columns([
                    Column::Id,
                    Column::WorkspaceId,
                    Column::SchemaId,
                    Column::SchemaVersion,
                    Column::EntityType,
                    Column::CreatedAt,
                    Column::UpdatedAt,
                    Column::CreatedBy,
                    Column::UpdatedBy,
                ])
                .column_as(Expr::col(Column::Data).cast_as(Alias::new("text")), "data")
                .order_by_asc(Column::Id)
                .limit(PAGE_SIZE);
            if let Some(id) = cursor {
                query = query.filter(Column::Id.gt(id));
            }
            let page = query
                .into_model::<EntityAttributes>()
                .all(&txn)
                .await
                .internal()?;
            if page.is_empty() {
                break;
            }
            for record in page {
                let mut hash = Context::new(&SHA256);
                hash.update(&serde_json::to_vec(&record).internal()?);
                let attributes = serde_json::from_str::<&RawValue>(&record.data).internal()?;
                let mut payload = String::new();
                canonical_json(attributes, &mut payload)?;
                hash.update(payload.as_bytes());
                sha256_by_entity_id.insert(record.id, hex::encode(hash.finish().as_ref()));
                cursor = Some(record.id);
            }
        }
        txn.commit().await.internal()?;
        Ok(Self {
            version: 1,
            sha256_by_entity_id,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.sha256_by_entity_id.len()
    }

    pub(crate) fn compare(&self, target: &Self) -> Result<EntityDifferences, YorishiroError> {
        if self.version != target.version {
            return Err(YorishiroError::Conflict {
                message: "entity manifests use different digest formats".into(),
            });
        }
        let mut diff = EntityDifferences {
            missing: Vec::new(),
            extra: Vec::new(),
            mismatched: Vec::new(),
        };
        for (&id, hash) in &self.sha256_by_entity_id {
            match target.sha256_by_entity_id.get(&id) {
                None => diff.missing.push(id),
                Some(other) if other != hash => diff.mismatched.push(id),
                Some(_) => {}
            }
        }
        diff.extra.extend(
            target
                .sha256_by_entity_id
                .keys()
                .filter(|id| !self.sha256_by_entity_id.contains_key(id))
                .copied(),
        );
        Ok(diff)
    }
}

impl EntityDifferences {
    pub(crate) const fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty() && self.mismatched.is_empty()
    }
}

/// Reads numeric tokens directly so conversion to an IEEE float cannot hide a changed digit.
fn canonical_json(raw: &RawValue, output: &mut String) -> Result<(), YorishiroError> {
    let text = raw.get();
    match text.as_bytes().first() {
        Some(b'{') => {
            let fields = serde_json::from_str::<BTreeMap<String, &RawValue>>(text).internal()?;
            output.push('{');
            for (index, (key, value)) in fields.into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(&key).internal()?);
                output.push(':');
                canonical_json(value, output)?;
            }
            output.push('}');
        }
        Some(b'[') => {
            let items = serde_json::from_str::<Vec<&RawValue>>(text).internal()?;
            output.push('[');
            for (index, value) in items.into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                canonical_json(value, output)?;
            }
            output.push(']');
        }
        Some(b'-' | b'0'..=b'9') => output.push_str(&canonical_number(text)?),
        _ => {
            let value = serde_json::from_str::<serde_json::Value>(text).internal()?;
            output.push_str(&serde_json::to_string(&value).internal()?);
        }
    }
    Ok(())
}

fn canonical_number(raw: &str) -> Result<String, YorishiroError> {
    let (sign, unsigned) = raw
        .strip_prefix('-')
        .map_or(("", raw), |digits| ("-", digits));
    let (coefficient, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let (whole, fraction) = coefficient.split_once('.').unwrap_or((coefficient, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Ok("0".into());
    }
    let trimmed = significant.trim_end_matches('0');
    let exponent = exponent.parse::<i64>().internal()?;
    let fraction = i64::try_from(fraction.len()).internal()?;
    let trailing = i64::try_from(significant.len() - trimmed.len()).internal()?;
    let exponent =
        exponent
            .checked_add(trailing - fraction)
            .ok_or_else(|| YorishiroError::Conflict {
                message: "entity number exponent cannot be normalized for cutover verification"
                    .into(),
            })?;
    Ok(format!("{sign}{trimmed}e{exponent}"))
}
