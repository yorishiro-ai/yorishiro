//! What in an observed scope needs a look: due and arrived triggers, unwatched ones, addressees, stages and weakened grounds.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::{Disposition, Item, Scope};
use crate::error::{ResultExt, YorishiroError};
use crate::models::entity_entities::{Authority, EntityRecord, UpstreamStated};

/// Every list and count below covers only undecided items, except `authority`, `upstreams` and `stages`.
#[derive(Default, Serialize, schemars::JsonSchema)]
pub(crate) struct Attention {
    /// The review date has come.
    due: Vec<Uuid>,
    /// The trigger arrived and the item was not opened since, so the signal has not worked yet.
    arrived_unopened: Vec<Uuid>,
    /// A trigger is written but nobody watches for it.
    unwatched: Vec<Uuid>,
    /// Planned and effective signals that differ, counted by direction; `unknown` when none is recorded.
    signal_mismatches: BTreeMap<String, usize>,
    /// Keyed by addressee; `unaddressed` holds items naming none.
    by_addressee: BTreeMap<String, Waiting>,
    /// Reappearances by kind. Only `natural` ones argue for raising an item.
    reappearances: BTreeMap<String, usize>,
    /// Items by the provenance authority they carry.
    authority: BTreeMap<Authority, usize>,
    /// Items by upstream name and then fingerprint, counting only declarations made after use.
    /// Items naming none, or naming it only before use, are not counted.
    upstreams: BTreeMap<String, BTreeMap<String, usize>>,
    /// Items by stage.
    stages: BTreeMap<String, usize>,
    /// Marked `verified` without a live record as evidence, so not counted as verified.
    broken_evidence: Vec<Uuid>,
}

#[derive(Default, Serialize, schemars::JsonSchema)]
pub(crate) struct Waiting {
    count: usize,
    oldest_waiting_since: Option<DateTime<Utc>>,
}

pub(super) async fn collect(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    scope: &Scope,
    records: &[EntityRecord],
    items: &BTreeMap<Uuid, Item>,
    observed_at: DateTime<Utc>,
) -> Result<Attention, YorishiroError> {
    let mut attention = Attention::default();
    let today = scope.today(observed_at);
    let evidence = live_evidence(conn, workspace_id, scope, records).await?;
    for record in records {
        let text = |field: Option<&String>| {
            field
                .and_then(|field| record.data.get(field))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let time = |field: Option<&String>| {
            text(field).and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        };
        let authority = record
            .provenance
            .as_ref()
            .map_or_else(Authority::default, |provenance| provenance.authority);
        *attention.authority.entry(authority).or_default() += 1;
        if let Some(stage) = text(scope.stage_field.as_ref()) {
            let shown = text(scope.evidence_field.as_ref())
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_some_and(|id| id != record.id && evidence.contains(&id));
            let counted_as = match stage {
                "verified" if scope.evidence_field.is_none() => Some("verified_unchecked"),
                "verified" if !shown => None,
                _ => Some(stage),
            };
            match counted_as {
                Some(stage) => *attention.stages.entry(stage.to_owned()).or_default() += 1,
                None => attention.broken_evidence.push(record.id),
            }
        }
        let Some(item) = items
            .get(&record.id)
            .filter(|item| item.disposition == Disposition::Undecided)
        else {
            continue;
        };
        let due = text(scope.due_field.as_ref())
            .and_then(|value| value.get(..10))
            .and_then(|date| date.parse::<NaiveDate>().ok())
            .is_some_and(|date| date <= today);
        if due {
            attention.due.push(record.id);
        }
        if let Some(arrived) = time(scope.trigger_arrived_field.as_ref())
            && scope.opened_field.is_some()
            && time(scope.opened_field.as_ref()).is_none_or(|opened| opened < arrived)
        {
            attention.arrived_unopened.push(record.id);
        }
        if scope.observer_field.is_some()
            && text(scope.trigger_field.as_ref()).is_some()
            && text(scope.observer_field.as_ref()).is_none()
        {
            attention.unwatched.push(record.id);
        }
        if let Some((planned, effective)) = text(scope.planned_signal_field.as_ref())
            .zip(text(scope.effective_signal_field.as_ref()))
            && planned != effective
        {
            let direction = text(scope.mismatch_direction_field.as_ref()).unwrap_or("unknown");
            *attention
                .signal_mismatches
                .entry(direction.to_owned())
                .or_default() += 1;
        }
        if scope.addressee_field.is_some() {
            let addressee = text(scope.addressee_field.as_ref()).unwrap_or("unaddressed");
            let waiting = attention
                .by_addressee
                .entry(addressee.to_owned())
                .or_default();
            waiting.count += 1;
            waiting.oldest_waiting_since = waiting
                .oldest_waiting_since
                .into_iter()
                .chain(item.waiting_since)
                .min();
        }
        if let Some(kind) = text(scope.reappearance_field.as_ref()) {
            *attention.reappearances.entry(kind.to_owned()).or_default() += 1;
        }
    }
    attention.upstreams = count_upstreams(records);
    Ok(attention)
}

fn count_upstreams(records: &[EntityRecord]) -> BTreeMap<String, BTreeMap<String, usize>> {
    let mut counts = BTreeMap::<String, BTreeMap<String, usize>>::new();
    for upstream in records
        .iter()
        .filter_map(|record| record.provenance.as_ref()?.upstream.as_ref())
    {
        let (name, fingerprint) = (upstream.name.trim(), upstream.fingerprint.trim());
        if upstream.stated == UpstreamStated::AfterUse
            && !name.is_empty()
            && !fingerprint.is_empty()
        {
            *counts
                .entry(name.to_owned())
                .or_default()
                .entry(fingerprint.to_owned())
                .or_default() += 1;
        }
    }
    counts
}

/// The evidence records that still exist, among those the scope's records name.
async fn live_evidence(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    scope: &Scope,
    records: &[EntityRecord],
) -> Result<HashSet<Uuid>, YorishiroError> {
    use crate::models::_entities::entity_entities::{Column, Entity};

    let Some(field) = &scope.evidence_field else {
        return Ok(HashSet::new());
    };
    let named: Vec<Uuid> = records
        .iter()
        .filter_map(|record| record.data.get(field).and_then(Value::as_str))
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    Ok(Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .filter(Column::Id.is_in(named))
        .select_only()
        .column(Column::Id)
        .into_tuple::<Uuid>()
        .all(conn)
        .await
        .internal()?
        .into_iter()
        .collect())
}

/// One item resting on a relation that no longer holds as recorded.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct Weakened {
    item_id: Uuid,
    relation_id: Uuid,
    source_id: Uuid,
    /// `source_changed`, `demoted` or `doubt_due`.
    cause: &'static str,
    /// `rebuild`, `remove` or `recheck`: a candidate for a person to decide.
    suggestion: &'static str,
}

pub(super) async fn weakened(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    item_ids: Vec<Uuid>,
    today: NaiveDate,
) -> Result<Vec<Weakened>, YorishiroError> {
    use crate::models::_entities::entity_relations::{Column, Entity};

    let relations = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::SourceId.is_in(item_ids))
        .order_by_asc(Column::Id)
        .all(conn)
        .await
        .internal()?;
    let stale = crate::models::entity_relations::stale_ids(
        conn,
        workspace_id,
        relations.iter().map(|relation| relation.id).collect(),
    )
    .await?;
    Ok(relations
        .into_iter()
        .filter_map(|relation| {
            let (cause, suggestion) = if relation.demotion_reason.is_some() {
                ("demoted", "remove")
            } else if stale.contains(&relation.id) {
                ("source_changed", "rebuild")
            } else if relation.doubt_after.is_some_and(|date| date < today) {
                ("doubt_due", "recheck")
            } else {
                return None;
            };
            Some(Weakened {
                item_id: relation.source_id,
                relation_id: relation.id,
                source_id: relation.target_id,
                cause,
                suggestion,
            })
        })
        .collect())
}
