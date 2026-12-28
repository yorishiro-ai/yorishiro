//! Why stale relations are stale: the target version a snapshot names, compared with the target as it is now.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sea_orm::ConnectionTrait;
use sea_orm::entity::prelude::*;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{entity_entities as entities, entity_versions as versions};

/// What changed in a stale relation's target since the snapshot.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    /// The data differs.
    DataChanged,
    /// The data is the same under another schema version.
    SchemaChanged,
    /// The data and schema version are the same; only the record was written again.
    ContentUnchanged,
    /// The snapshot's version is not stored apart from the current one, as when the workspace keeps no versions.
    HistoryUnavailable,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct StaleRelationReason {
    pub reason: StaleReason,
    pub count: i64,
}

/// One change to a target and how many stale relations it accounts for.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct StaleTargetChange {
    pub target_id: Uuid,
    pub reference_version: i32,
    pub count: i64,
    pub reason: StaleReason,
    /// Top-level data fields that differ from the snapshot's version.
    /// A write made while versioning was suspended can replace that version, so fields it changed are missing.
    pub changed_fields: Vec<String>,
    /// The target is under another schema version, whether or not its data also changed.
    pub schema_changed: bool,
}

/// The comparison shared by every relation holding the same snapshot of the same target.
#[derive(Clone)]
pub(super) struct Explanation {
    pub(super) reason: StaleReason,
    /// Top-level data fields that differ.
    pub(super) changed_fields: Vec<String>,
    pub(super) schema_changed: bool,
}

/// A target and the version a relation's snapshot names.
pub(super) type Snapshot = (Uuid, i32);

/// Targets whose states are loaded by one statement.
const CHUNK: usize = 500;

/// Targets listed in a report.
const LISTED_CHANGES: usize = 100;

/// The stale relations of a report, explained per snapshot.
pub(super) struct Breakdown {
    pub(super) by_reason: Vec<StaleRelationReason>,
    pub(super) changes: Vec<StaleTargetChange>,
    explanations: HashMap<Snapshot, Explanation>,
}

impl Breakdown {
    pub(super) fn explain(&self, target_id: Uuid, version: i32) -> Option<&Explanation> {
        self.explanations.get(&(target_id, version))
    }
}

/// Explains each group of stale relations sharing a target and snapshot version, given with its size.
pub(super) async fn breakdown(
    conn: &impl ConnectionTrait,
    groups: Vec<(Uuid, i32, i64)>,
) -> Result<Breakdown, YorishiroError> {
    let snapshots: Vec<Snapshot> = groups
        .iter()
        .map(|&(target, version, _)| (target, version))
        .collect();
    let explanations = explain(conn, &snapshots).await?;
    let mut reasons = BTreeMap::new();
    let mut changes: Vec<StaleTargetChange> = groups
        .into_iter()
        .filter_map(|(target_id, reference_version, count)| {
            let explanation = explanations.get(&(target_id, reference_version))?;
            *reasons.entry(explanation.reason).or_insert(0) += count;
            Some(StaleTargetChange {
                target_id,
                reference_version,
                count,
                reason: explanation.reason,
                changed_fields: explanation.changed_fields.clone(),
                schema_changed: explanation.schema_changed,
            })
        })
        .collect();
    changes.sort_by_key(|change| {
        (
            std::cmp::Reverse(change.count),
            change.target_id,
            change.reference_version,
        )
    });
    changes.truncate(LISTED_CHANGES);
    Ok(Breakdown {
        by_reason: reasons
            .into_iter()
            .map(|(reason, count)| StaleRelationReason { reason, count })
            .collect(),
        changes,
        explanations,
    })
}

/// Compares each snapshot with its target.
///
/// shortcut: loads both states of every snapshot; compare in SQL if stale reports reach many thousands of targets.
async fn explain(
    conn: &impl ConnectionTrait,
    snapshots: &[Snapshot],
) -> Result<HashMap<Snapshot, Explanation>, YorishiroError> {
    let mut explanations = HashMap::with_capacity(snapshots.len());
    for chunk in snapshots.chunks(CHUNK) {
        let targets: BTreeSet<Uuid> = chunk.iter().map(|(target, _)| *target).collect();
        let numbers: BTreeSet<i32> = chunk.iter().map(|(_, version)| *version).collect();
        let current: HashMap<Uuid, entities::Model> = entities::Entity::find()
            .filter(entities::Column::Id.is_in(targets.iter().copied()))
            .all(conn)
            .await
            .internal()?
            .into_iter()
            .map(|entity| (entity.id, entity))
            .collect();
        let stored: HashMap<Snapshot, versions::Model> = versions::Entity::find()
            .filter(versions::Column::EntityId.is_in(targets))
            .filter(versions::Column::Version.is_in(numbers))
            .all(conn)
            .await
            .internal()?
            .into_iter()
            .map(|row| ((row.entity_id, row.version), row))
            .collect();
        for snapshot @ &(target, version) in chunk {
            let then = stored.get(snapshot);
            let now = current.get(&target).filter(|now| now.version > version);
            explanations.insert(
                *snapshot,
                then.zip(now)
                    .map_or_else(unavailable, |(then, now)| compare(then, now)),
            );
        }
    }
    Ok(explanations)
}

const fn unavailable() -> Explanation {
    Explanation {
        reason: StaleReason::HistoryUnavailable,
        changed_fields: Vec::new(),
        schema_changed: false,
    }
}

fn compare(then: &versions::Model, now: &entities::Model) -> Explanation {
    let changed_fields = changed_fields(&then.data, &now.data);
    let schema_changed =
        (then.schema_id, then.schema_version) != (now.schema_id, now.schema_version);
    let reason = if !changed_fields.is_empty() {
        StaleReason::DataChanged
    } else if schema_changed {
        StaleReason::SchemaChanged
    } else {
        StaleReason::ContentUnchanged
    };
    Explanation {
        reason,
        changed_fields,
        schema_changed,
    }
}

fn changed_fields(then: &Value, now: &Value) -> Vec<String> {
    let keys: BTreeSet<&String> = [then, now]
        .iter()
        .filter_map(|data| data.as_object())
        .flat_map(serde_json::Map::keys)
        .collect();
    keys.into_iter()
        .filter(|key| then.get(key.as_str()) != now.get(key.as_str()))
        .cloned()
        .collect()
}
