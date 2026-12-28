//! Why stale relations are stale: the target version a snapshot names, compared with the target as it is now.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sea_orm::entity::prelude::*;
use sea_orm::sea_query::ExprTrait;
use sea_orm::{Condition, ConnectionTrait, FromQueryResult, QuerySelect, Select};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{
    entity_entities as entities, entity_relations as relations, entity_versions as versions,
};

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
    /// The snapshot's state is not kept: the workspace keeps no versions, or its version was written over after the snapshot.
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

/// The stale relations holding one snapshot version of one target.
#[derive(FromQueryResult)]
struct Group {
    workspace_id: Uuid,
    target_id: Uuid,
    reference_version: i32,
    count: i64,
    /// Relations among them that record when their snapshot was taken.
    dated: i64,
    /// When the earliest of those snapshots was taken.
    taken_at: Option<DateTimeWithTimeZone>,
}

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

/// Explains `stale`, the stale relations whose targets' history the caller can read.
pub(super) async fn breakdown(
    conn: &impl ConnectionTrait,
    stale: Select<relations::Entity>,
) -> Result<Breakdown, YorishiroError> {
    // Relations sharing a target and snapshot version are explained once.
    let groups = stale
        .select_only()
        .column(relations::Column::WorkspaceId)
        .column(relations::Column::TargetId)
        .column(relations::Column::ReferenceVersion)
        .column_as(Expr::col(relations::Column::Id).count(), "count")
        .column_as(Expr::col(relations::Column::ReferencedAt).count(), "dated")
        .column_as(Expr::col(relations::Column::ReferencedAt).min(), "taken_at")
        .group_by(relations::Column::WorkspaceId)
        .group_by(relations::Column::TargetId)
        .group_by(relations::Column::ReferenceVersion)
        .into_model::<Group>()
        .all(conn)
        .await
        .internal()?;
    let explanations = explain(conn, &groups).await?;
    let mut reasons = BTreeMap::new();
    let mut changes: Vec<StaleTargetChange> = groups
        .into_iter()
        .filter_map(|group| {
            let Group {
                target_id,
                reference_version,
                count,
                ..
            } = group;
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

/// Compares each group's snapshot with its target.
///
/// shortcut: loads both states of every snapshot; compare in SQL if stale reports reach many thousands of targets.
async fn explain(
    conn: &impl ConnectionTrait,
    groups: &[Group],
) -> Result<HashMap<Snapshot, Explanation>, YorishiroError> {
    let mut explanations = HashMap::with_capacity(groups.len());
    for chunk in groups.chunks(CHUNK) {
        let workspaces: BTreeSet<Uuid> = chunk.iter().map(|group| group.workspace_id).collect();
        let targets: BTreeSet<Uuid> = chunk.iter().map(|group| group.target_id).collect();
        // Grouped by version, so only the named pairs are loaded and not every version of every target.
        let mut by_version: BTreeMap<i32, Vec<Uuid>> = BTreeMap::new();
        for group in chunk {
            by_version
                .entry(group.reference_version)
                .or_default()
                .push(group.target_id);
        }
        let named = by_version
            .into_iter()
            .fold(Condition::any(), |named, (version, ids)| {
                named.add(
                    Condition::all()
                        .add(versions::Column::Version.eq(version))
                        .add(versions::Column::EntityId.is_in(ids)),
                )
            });
        let current: HashMap<Uuid, entities::Model> = entities::Entity::find()
            .filter(entities::Column::Id.is_in(targets.iter().copied()))
            .all(conn)
            .await
            .internal()?
            .into_iter()
            .map(|entity| (entity.id, entity))
            .collect();
        // The first two filters let the `(workspace_id, entity_id, version)` index serve the lookup.
        let stored: HashMap<Snapshot, versions::Model> = versions::Entity::find()
            .filter(versions::Column::WorkspaceId.is_in(workspaces))
            .filter(versions::Column::EntityId.is_in(targets))
            .filter(named)
            .all(conn)
            .await
            .internal()?
            .into_iter()
            .map(|row| ((row.entity_id, row.version), row))
            .collect();
        for group in chunk {
            let snapshot = (group.target_id, group.reference_version);
            // A row written after the snapshot may hold a later state under the same number.
            let then = stored.get(&snapshot).filter(|then| {
                // One undated snapshot might predate anything, so it leaves the whole group unknown.
                group.dated == group.count && group.taken_at.is_some_and(|at| then.created_at <= at)
            });
            let now = current
                .get(&group.target_id)
                .filter(|now| now.version > group.reference_version);
            explanations.insert(
                snapshot,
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
