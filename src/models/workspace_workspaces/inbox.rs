//! Observes the outstanding work in a declared workspace entity scope.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use loco_rs::app::AppContext;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;
use crate::models::entity_entities::{self, ListEntitiesQuery};
use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};
use crate::models::pagination::ListParams;

mod attention;

const MAX_ITEMS: i64 = 1000;

#[derive(Clone, Deserialize, PartialEq, Serialize, schemars::JsonSchema)]
pub(crate) struct Scope {
    entity_type: String,
    filter: Option<Value>,
    category_field: Option<String>,
    status_field: String,
    /// Explicit status classifications. Missing and undeclared values stay undecided.
    dispositions: BTreeMap<String, Disposition>,
    /// ISO 8601 timestamp for entry into the current wait.
    waiting_since_field: Option<String>,
    /// ISO 8601 timestamp of the last review, independent of the wait.
    last_checked_at_field: Option<String>,
    /// Number of applicable scenes observed during the current wait.
    scenes_waited_field: Option<String>,
    /// Reason recorded for the latest applicable scene where the item was left unopened.
    missed_scene_reason_field: Option<String>,
    decision_reason_field: Option<String>,
    decided_by_field: Option<String>,
    /// A decided or closed item lacking any of these fields, such as the parts of an identity key, stays undecided.
    #[serde(default)]
    required_fields: Vec<String>,
    /// The date an undecided item is to be looked at again.
    due_field: Option<String>,
    /// The day due dates are compared with; today in UTC when omitted.
    as_of: Option<chrono::NaiveDate>,
    /// The event that would reopen an item.
    trigger_field: Option<String>,
    /// Who watches for that event. A trigger nobody watches is only a wish.
    observer_field: Option<String>,
    /// Timestamp of the event's arrival.
    trigger_arrived_field: Option<String>,
    /// Timestamp of the last time the item was opened.
    opened_field: Option<String>,
    /// The signal expected to bring the item back, and the one that did.
    planned_signal_field: Option<String>,
    effective_signal_field: Option<String>,
    /// Which way the two differ, when known.
    mismatch_direction_field: Option<String>,
    /// Who is expected to resume the item.
    addressee_field: Option<String>,
    /// `natural` when the item came up again by itself, `review` when an inspection found it.
    reappearance_field: Option<String>,
    /// `placed`, `received`, `done` or `verified`.
    stage_field: Option<String>,
    /// ID of the record showing what was seen; `verified` counts only while it names a live record; without this field such items count as `verified_unchecked`.
    evidence_field: Option<String>,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct Snapshot {
    workspace_id: Uuid,
    scope: Scope,
    observed_at: DateTime<Utc>,
    exact: bool,
    items: BTreeMap<Uuid, Item>,
    stale_relations: Option<u64>,
    retention: RetentionCounts,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct InboxQuery {
    scope: Scope,
    /// The snapshot from an earlier observation of the same scope.
    previous: Option<Snapshot>,
    limits: Option<WaitLimits>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WaitLimits {
    /// Outstanding items in a category at which waiting items are raised.
    items: Option<usize>,
    /// Applicable scene arrivals during an item's wait at which it is raised.
    scenes: Option<u64>,
    /// Age in seconds at which a wait is raised.
    seconds: Option<u64>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct Inbox {
    snapshot: Snapshot,
    by_category: BTreeMap<String, CategoryCounts>,
    /// Total undecided entities in the observed scope.
    undecided_count: usize,
    /// Absent when no comparable and complete snapshot is supplied.
    changes: Option<Vec<Change>>,
    escalated: Vec<Escalation>,
    attention: attention::Attention,
    /// Items that rest on a relation that no longer holds as recorded, with a suggested disposition; nothing is changed.
    /// Absent when the caller cannot list relations in this workspace.
    weakened: Option<Vec<attention::Weakened>>,
    count_changes: Option<CountChanges>,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
struct RetentionCounts {
    demote: u64,
    restore: u64,
}

#[derive(Serialize, schemars::JsonSchema)]
struct CountChanges {
    undecided: i64,
    stale_relations: Option<i64>,
    retention_demote: i64,
    retention_restore: i64,
}

#[derive(Serialize, schemars::JsonSchema)]
struct Escalation {
    item_id: Uuid,
    reasons: Vec<&'static str>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    Undecided,
    Decided,
    Unchanged,
    Closed,
}

#[derive(Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct Item {
    pub(crate) category: String,
    pub(crate) disposition: Disposition,
    /// Absent when the source cannot establish when the wait begins.
    pub(crate) waiting_since: Option<DateTime<Utc>>,
    pub(crate) last_checked_at: Option<DateTime<Utc>>,
    scenes_waited: Option<u64>,
    missed_scene_reason: Option<String>,
    decision_reason: Option<String>,
    decided_by: Option<String>,
}

#[derive(Default, Serialize, schemars::JsonSchema)]
pub(crate) struct CategoryCounts {
    pub(crate) expected: usize,
    pub(crate) undecided: usize,
    pub(crate) decided: usize,
    /// Decisions that explicitly kept the prior state, included in `decided`.
    unchanged: usize,
    pub(crate) closed: usize,
    pub(crate) oldest_waiting_since: Option<DateTime<Utc>>,
    pub(crate) unknown_waiting_since: usize,
    missed_scene_reasons: BTreeMap<String, usize>,
}

fn counts(items: &BTreeMap<Uuid, Item>) -> BTreeMap<String, CategoryCounts> {
    let mut categories: BTreeMap<String, CategoryCounts> = BTreeMap::new();
    for item in items.values() {
        let category = categories.entry(item.category.clone()).or_default();
        category.expected += 1;
        match item.disposition {
            Disposition::Undecided => {
                category.undecided += 1;
                if let Some(reason) = &item.missed_scene_reason {
                    *category
                        .missed_scene_reasons
                        .entry(reason.clone())
                        .or_default() += 1;
                }
                if let Some(since) = item.waiting_since {
                    category.oldest_waiting_since = Some(
                        category
                            .oldest_waiting_since
                            .map_or(since, |oldest| oldest.min(since)),
                    );
                } else {
                    category.unknown_waiting_since += 1;
                }
            }
            Disposition::Decided => category.decided += 1,
            Disposition::Unchanged => {
                category.decided += 1;
                category.unchanged += 1;
            }
            Disposition::Closed => category.closed += 1,
        }
    }
    categories
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct Change {
    pub(crate) item_id: Uuid,
    pub(crate) before: Option<Item>,
    pub(crate) after: Option<Item>,
}

/// Compares two observations of the same authorized scope.
fn changes(previous: &BTreeMap<Uuid, Item>, current: &BTreeMap<Uuid, Item>) -> Vec<Change> {
    let mut changes = Vec::new();
    for (&item_id, before) in previous {
        let after = current.get(&item_id);
        if after.is_none_or(|after| {
            (before.category.as_str(), before.disposition)
                != (after.category.as_str(), after.disposition)
        }) {
            changes.push(Change {
                item_id,
                before: Some(before.clone()),
                after: after.cloned(),
            });
        }
    }
    for (&item_id, after) in current {
        if !previous.contains_key(&item_id) {
            changes.push(Change {
                item_id,
                before: None,
                after: Some(after.clone()),
            });
        }
    }
    changes
}

pub(crate) async fn observe(
    ctx: &AppContext,
    actor: AuthContext,
    workspace_id: Uuid,
    query: InboxQuery,
) -> Result<Inbox, YorishiroError> {
    query.scope.validate()?;
    // A selected workspace wins over the session target, so another one named in the path is refused here.
    crate::models::iam::access::check_workspace_target(&ctx.db, &actor, workspace_id).await?;
    WorkspaceSession::snapshot_read(
        ctx,
        actor,
        WorkspaceTarget::Workspace(workspace_id),
        Action::ListEntities,
        async |session| {
            let mut records = entity_entities::list(
                session.txn(),
                workspace_id,
                ListEntitiesQuery {
                    entity_type: Some(query.scope.entity_type.clone()),
                    filter: query.scope.filter.clone(),
                    page: ListParams::new(Some(MAX_ITEMS + 1), None),
                    ..Default::default()
                },
            )
            .await?;
            let limit = usize::try_from(MAX_ITEMS).unwrap_or(usize::MAX);
            let exact = records.len() <= limit;
            records.truncate(limit);
            let items: BTreeMap<Uuid, Item> = records
                .iter()
                .map(|record| (record.id, query.scope.item(&record.data)))
                .collect();
            let observed_at = crate::data::time::now();
            let attention = attention::collect(
                session.txn(),
                workspace_id,
                &query.scope,
                &records,
                &items,
                observed_at,
            )
            .await?;
            let (demote, restore) = crate::models::entity_retention_events::candidate_counts(
                session.txn(),
                workspace_id,
                observed_at,
            )
            .await?;
            let (stale_relations, weakened) =
                relation_report(session, &items, query.scope.today(observed_at)).await?;
            let previous = query.previous.as_ref().filter(|previous| {
                exact
                    && previous.exact
                    && previous.workspace_id == workspace_id
                    && previous.scope == query.scope
                    && previous.observed_at <= observed_at
                    && previous.items.len() <= limit
            });
            let changes = previous.map(|previous| changes(&previous.items, &items));
            let by_category = counts(&items);
            let undecided_count = by_category
                .values()
                .map(|category| category.undecided)
                .sum();
            let count_changes = previous.map(|previous| {
                let waiting_before = undecided(&previous.items);
                CountChanges {
                    undecided: difference(undecided(&items), waiting_before),
                    stale_relations: stale_relations
                        .zip(previous.stale_relations)
                        .map(|(current, before)| difference(current, before)),
                    retention_demote: difference(demote, previous.retention.demote),
                    retention_restore: difference(restore, previous.retention.restore),
                }
            });
            let escalated = query.limits.map_or_else(Vec::new, |limits| {
                limits.escalated(&items, &by_category, observed_at)
            });
            Ok(Inbox {
                by_category,
                undecided_count,
                snapshot: Snapshot {
                    workspace_id,
                    scope: query.scope,
                    observed_at,
                    exact,
                    items,
                    stale_relations,
                    retention: RetentionCounts { demote, restore },
                },
                changes,
                escalated,
                attention,
                weakened,
                count_changes,
            })
        },
    )
    .await
}

fn undecided(items: &BTreeMap<Uuid, Item>) -> u64 {
    items
        .values()
        .filter(|item| item.disposition == Disposition::Undecided)
        .count() as u64
}

fn difference(current: u64, before: u64) -> i64 {
    i64::try_from(i128::from(current) - i128::from(before)).unwrap_or(if current > before {
        i64::MAX
    } else {
        i64::MIN
    })
}

/// Both absent when the caller cannot list relations in this workspace.
async fn relation_report(
    session: &WorkspaceSession,
    items: &BTreeMap<Uuid, Item>,
    today: chrono::NaiveDate,
) -> Result<(Option<u64>, Option<Vec<attention::Weakened>>), YorishiroError> {
    if !session.permits(Action::ListRelations).await? {
        return Ok((None, None));
    }
    let workspace_id = session.workspace_id()?;
    let stale = crate::models::entity_relations::stale_count(session.txn(), workspace_id).await?;
    let weakened = attention::weakened(
        session.txn(),
        workspace_id,
        items.keys().copied().collect(),
        today,
    )
    .await?;
    Ok((Some(stale), Some(weakened)))
}

impl Scope {
    /// The day review dates are compared with.
    fn today(&self, observed_at: DateTime<Utc>) -> chrono::NaiveDate {
        self.as_of.unwrap_or_else(|| observed_at.date_naive())
    }

    fn validate(&self) -> Result<(), YorishiroError> {
        if self.entity_type.trim().is_empty()
            || self.status_field.trim().is_empty()
            || self
                .filter
                .as_ref()
                .is_some_and(|filter| !filter.is_object())
        {
            return Err(YorishiroError::invalid_input(
                "inbox scope needs an entity type, a status field, and an object filter when provided",
                "check the scope arguments",
            ));
        }
        // An empty name would read as configured and report every item as lacking the value.
        let mapped = [
            &self.category_field,
            &self.waiting_since_field,
            &self.last_checked_at_field,
            &self.scenes_waited_field,
            &self.missed_scene_reason_field,
            &self.decision_reason_field,
            &self.decided_by_field,
            &self.due_field,
            &self.trigger_field,
            &self.observer_field,
            &self.trigger_arrived_field,
            &self.opened_field,
            &self.planned_signal_field,
            &self.effective_signal_field,
            &self.mismatch_direction_field,
            &self.addressee_field,
            &self.reappearance_field,
            &self.stage_field,
            &self.evidence_field,
        ];
        if mapped
            .into_iter()
            .flatten()
            .chain(&self.required_fields)
            .any(|field| field.trim().is_empty())
        {
            return Err(YorishiroError::invalid_input(
                "inbox scope names an empty field",
                "omit a field that is not measured",
            ));
        }
        Ok(())
    }

    fn item(&self, data: &Value) -> Item {
        let text = |field: &str| data.get(field).and_then(Value::as_str);
        let timestamp = |field: Option<&str>| {
            field
                .and_then(text)
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|time| time.with_timezone(&Utc))
        };
        let present = |field: &String| {
            data.get(field)
                .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        };
        Item {
            category: self
                .category_field
                .as_deref()
                .and_then(text)
                .unwrap_or(&self.entity_type)
                .to_owned(),
            disposition: text(&self.status_field)
                .and_then(|status| self.dispositions.get(status))
                .copied()
                .filter(|_| self.required_fields.iter().all(present))
                .unwrap_or(Disposition::Undecided),
            waiting_since: timestamp(self.waiting_since_field.as_deref()),
            last_checked_at: timestamp(self.last_checked_at_field.as_deref()),
            scenes_waited: self
                .scenes_waited_field
                .as_deref()
                .and_then(|field| data.get(field))
                .and_then(Value::as_u64),
            missed_scene_reason: self
                .missed_scene_reason_field
                .as_deref()
                .and_then(text)
                .map(str::to_owned),
            decision_reason: self
                .decision_reason_field
                .as_deref()
                .and_then(text)
                .map(str::to_owned),
            decided_by: self
                .decided_by_field
                .as_deref()
                .and_then(text)
                .map(str::to_owned),
        }
    }
}

impl WaitLimits {
    fn escalated(
        &self,
        items: &BTreeMap<Uuid, Item>,
        categories: &BTreeMap<String, CategoryCounts>,
        now: DateTime<Utc>,
    ) -> Vec<Escalation> {
        let mut waiting: Vec<_> = items
            .iter()
            .filter(|(_, item)| item.disposition == Disposition::Undecided)
            .collect();
        waiting.sort_by_key(|(id, item)| (item.waiting_since.is_none(), item.waiting_since, **id));
        waiting
            .into_iter()
            .filter_map(|(&item_id, item)| {
                let mut reasons = Vec::new();
                if self
                    .items
                    .is_some_and(|limit| categories[&item.category].undecided >= limit)
                {
                    reasons.push("item_limit");
                }
                if item
                    .scenes_waited
                    .zip(self.scenes)
                    .is_some_and(|(seen, limit)| seen >= limit)
                {
                    reasons.push("scene_limit");
                }
                if item
                    .waiting_since
                    .zip(self.seconds)
                    .is_some_and(|(since, limit)| {
                        u64::try_from((now - since).num_seconds()).is_ok_and(|age| age >= limit)
                    })
                {
                    reasons.push("wait_limit");
                }
                (!reasons.is_empty()).then_some(Escalation { item_id, reasons })
            })
            .collect()
    }
}
