//! The `entity_retention_events` table: how each record is kept, and the evidence for changing that.
//!
//! A record is `active` until demoted to `reference`, from which it can be `folded` away or restored.
//! The log is append-only and the state is read from it.
//! Nothing here demotes, folds, restores or deletes on its own: it records decisions and names candidates with their reasons.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    sea_query::{Expr, ExprTrait, Query, SelectStatement},
};
use uuid::Uuid;

use super::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};
use crate::error::{ResultExt, YorishiroError};

pub use super::_entities::entity_retention_events::{ActiveModel, Column, Entity, Model};
use crate::models::_entities::{entity_entities, entity_reference_counts, entity_relations};
use crate::models::db_enum::db_enum;
use crate::models::entity_reference_counts::ReferenceOutcome;

crate::models::stamped::stamped_behavior!(id, created);

const MAX_REASON_CHARS: usize = 2000;
/// The longest quiet period a demotion candidate can be asked for.
const MAX_QUIET_DAYS: u32 = 3650;
const DEFAULT_QUIET_DAYS: u32 = 90;

db_enum! {
    /// What happened to how a record is kept.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RetentionEvent {
        /// Someone checked the record; its observation period starts again.
        Reviewed = "reviewed",
        /// Kept for reference only.
        Demoted = "demoted",
        /// Put away, after being reference only.
        Folded = "folded",
        /// Back to ordinary use.
        Restored = "restored",
        /// It was missed while demoted or folded.
        Needed = "needed",
        /// A restore candidacy was seen and set aside; only newer signals raise it again.
        Dismissed = "dismissed",
    }
}

db_enum! {
    /// How a record is kept now.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RetentionState {
        Active = "active",
        Reference = "reference",
        Folded = "folded",
    }
}

db_enum! {
    /// Which candidates to list.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CandidateKind {
        Demote = "demote",
        Restore = "restore",
    }
}

/// One entry of a record's history.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct RetentionEntry {
    pub event: RetentionEvent,
    pub reason: String,
    /// What would bring a demoted record back, as stated at its demotion.
    pub revisit_when: Option<String>,
    pub at: DateTime<Utc>,
}

/// How one record is kept, with its history.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct Retention {
    pub entity_id: Uuid,
    pub state: RetentionState,
    /// The last time the record was reviewed, or its keeping changed by a decision.
    pub last_reviewed_at: Option<DateTime<Utc>>,
    /// The last declaration that the record changed a decision; absent when none was ever declared.
    pub last_changed_decision_at: Option<DateTime<Utc>>,
    /// Oldest first.
    pub history: Vec<RetentionEntry>,
}

/// One record that could be demoted or restored, and why.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct RetentionCandidate {
    pub entity_id: Uuid,
    pub entity_type: String,
    pub state: RetentionState,
    pub reasons: Vec<String>,
}

pub struct CandidateQuery {
    pub kind: CandidateKind,
    /// For demotion: how many days the record was in ordinary use with no declared changed decision.
    pub quiet_days: Option<u32>,
    pub entity_type: Option<String>,
    pub page: crate::models::pagination::ListParams,
}

fn refuse(message: impl Into<String>, hint: impl Into<String>) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: message.into(),
        details: vec![],
        hint: hint.into(),
    }
}

fn state_of(history: &[Model]) -> RetentionState {
    history
        .iter()
        .rev()
        .find_map(|entry| match RetentionEvent::from_db_str(&entry.kind) {
            Some(RetentionEvent::Demoted) => Some(RetentionState::Reference),
            Some(RetentionEvent::Folded) => Some(RetentionState::Folded),
            Some(RetentionEvent::Restored) => Some(RetentionState::Active),
            _ => None,
        })
        .unwrap_or(RetentionState::Active)
}

/// Whether `event` applies to a record in `state`.
const fn applies(event: RetentionEvent, state: RetentionState) -> bool {
    match event {
        RetentionEvent::Reviewed => true,
        RetentionEvent::Demoted => matches!(state, RetentionState::Active),
        RetentionEvent::Folded => matches!(state, RetentionState::Reference),
        RetentionEvent::Restored | RetentionEvent::Needed | RetentionEvent::Dismissed => {
            !matches!(state, RetentionState::Active)
        }
    }
}

async fn history(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_ids: Vec<Uuid>,
) -> Result<BTreeMap<Uuid, Vec<Model>>, YorishiroError> {
    let entries = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityId.is_in(entity_ids))
        .order_by_asc(Column::CreatedAt)
        .order_by_asc(Column::Id)
        .all(conn)
        .await
        .internal()?;
    let mut by_entity: BTreeMap<Uuid, Vec<Model>> = BTreeMap::new();
    for entry in entries {
        by_entity.entry(entry.entity_id).or_default().push(entry);
    }
    Ok(by_entity)
}

/// The records among `entity_ids` that are demoted or folded, with their state.
pub(crate) async fn out_of_use(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_ids: Vec<Uuid>,
) -> Result<BTreeMap<Uuid, RetentionState>, YorishiroError> {
    Ok(history(conn, workspace_id, entity_ids)
        .await?
        .into_iter()
        .map(|(entity_id, entries)| (entity_id, state_of(&entries)))
        .filter(|(_, state)| *state != RetentionState::Active)
        .collect())
}

async fn require_record(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<entity_entities::Model, YorishiroError> {
    entity_entities::Entity::find_by_id(entity_id)
        .filter(entity_entities::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_entities::Column::DeletedAt.is_null())
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| YorishiroError::not_found(format!("entity '{entity_id}' was not found")))
}

async fn read(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<Retention, YorishiroError> {
    let entries = history(conn, workspace_id, vec![entity_id])
        .await?
        .remove(&entity_id)
        .unwrap_or_default();
    let changed = entity_reference_counts::Entity::find()
        .filter(entity_reference_counts::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_reference_counts::Column::EntityId.eq(entity_id))
        .filter(
            entity_reference_counts::Column::Outcome
                .eq(ReferenceOutcome::ChangedDecision.as_db_str()),
        )
        .all(conn)
        .await
        .internal()?;
    let state = state_of(&entries);
    let history = entries
        .into_iter()
        .map(|entry| {
            Ok(RetentionEntry {
                event: RetentionEvent::from_db_str(&entry.kind)
                    .ok_or_else(|| {
                        sea_orm::DbErr::Custom(format!("bad retention event {}", entry.kind))
                    })
                    .internal()?,
                reason: entry.reason,
                revisit_when: entry.revisit_when,
                at: entry.created_at.with_timezone(&Utc),
            })
        })
        .collect::<Result<Vec<_>, YorishiroError>>()?;
    Ok(Retention {
        entity_id,
        state,
        last_reviewed_at: history
            .iter()
            .rev()
            .find(|entry| {
                !matches!(
                    entry.event,
                    RetentionEvent::Needed | RetentionEvent::Dismissed
                )
            })
            .map(|entry| entry.at),
        last_changed_decision_at: changed
            .iter()
            .map(|row| row.last_at.with_timezone(&Utc))
            .max(),
        history,
    })
}

pub(crate) async fn get_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
) -> Result<Retention, YorishiroError> {
    WorkspaceSession::read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Action::GetEntity,
        async |session| {
            let workspace_id = session.workspace_id()?;
            require_record(session.txn(), workspace_id, entity_id).await?;
            read(session.txn(), workspace_id, entity_id).await
        },
    )
    .await
}

/// Records one decision or observation about how a record is kept.
pub(crate) async fn record_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
    event: RetentionEvent,
    reason: String,
    revisit_when: Option<String>,
) -> Result<Retention, YorishiroError> {
    for (name, value) in [
        ("reason", Some(&reason)),
        ("revisit_when", revisit_when.as_ref()),
    ] {
        if value.is_some_and(|value| {
            value.trim().is_empty() || value.chars().count() > MAX_REASON_CHARS
        }) {
            return Err(refuse(
                format!("{name} must hold 1 to {MAX_REASON_CHARS} characters"),
                format!("shorten or fill in {name}"),
            ));
        }
    }
    if revisit_when.is_some() && event != RetentionEvent::Demoted {
        return Err(refuse(
            "revisit_when belongs to a demotion",
            "pass it with event=demoted",
        ));
    }
    WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Some(Action::UpdateEntity),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            // Concurrent decisions on one record take turns, so each sees the state the last one left.
            crate::models::entity_versions::lock_entity(txn, workspace_id, entity_id).await?;
            require_record(txn, workspace_id, entity_id).await?;
            let state = state_of(
                history(txn, workspace_id, vec![entity_id])
                    .await?
                    .get(&entity_id)
                    .map_or(&[][..], Vec::as_slice),
            );
            if !applies(event, state) {
                return Err(YorishiroError::Conflict {
                    message: format!(
                        "'{}' does not apply to a record that is {}",
                        event.as_db_str(),
                        state.as_db_str()
                    ),
                });
            }
            Entity::insert(ActiveModel {
                id: ActiveValue::Set(crate::db::ordered_id()),
                workspace_id: ActiveValue::Set(workspace_id),
                entity_id: ActiveValue::Set(entity_id),
                kind: ActiveValue::Set(event.as_db_str().to_owned()),
                reason: ActiveValue::Set(reason.trim().to_owned()),
                revisit_when: ActiveValue::Set(revisit_when.map(|value| value.trim().to_owned())),
                actor_id: ActiveValue::Set(session.ctx.access_key_id),
                created_at: ActiveValue::Set(crate::data::time::now().into()),
            })
            .exec_without_returning(txn)
            .await
            .internal()?;
            read(txn, workspace_id, entity_id).await
        },
    )
    .await
}

/// Lists records to consider demoting or restoring, each with its reasons.
pub(crate) async fn candidates_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    query: CandidateQuery,
) -> Result<Vec<RetentionCandidate>, YorishiroError> {
    let quiet_days = query.quiet_days.unwrap_or(DEFAULT_QUIET_DAYS);
    if !(1..=MAX_QUIET_DAYS).contains(&quiet_days) {
        return Err(refuse(
            format!("quiet_days must be 1 to {MAX_QUIET_DAYS}"),
            "ask for another period",
        ));
    }
    let workspace_id =
        super::iam::access::read_workspace(&ctx.db, actor, Action::ListEntities).await?;
    WorkspaceSession::snapshot_read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Workspace(workspace_id),
        Action::ListEntities,
        async |session| {
            let txn = session.txn();
            match query.kind {
                CandidateKind::Demote => {
                    demotion_candidates(txn, workspace_id, &query, quiet_days).await
                }
                CandidateKind::Restore => restore_candidates(txn, workspace_id, &query).await,
            }
        },
    )
    .await
}

/// Matches a record that left ordinary use: a demotion or fold that no later state event superseded.
fn left_ordinary_use(mut events: SelectStatement) -> SelectStatement {
    let later = sea_orm::sea_query::Alias::new("later");
    let state_events = [
        RetentionEvent::Demoted.as_db_str(),
        RetentionEvent::Folded.as_db_str(),
        RetentionEvent::Restored.as_db_str(),
    ];
    let superseded = Query::select()
        .expr(Expr::val(1))
        .from_as(Entity, later.clone())
        .and_where(Expr::col((later.clone(), Column::EntityId)).equals((Entity, Column::EntityId)))
        .and_where(Expr::col((later.clone(), Column::Kind)).is_in(state_events))
        .and_where(Expr::col((later, Column::Id)).gt(Expr::col((Entity, Column::Id))))
        .to_owned();
    events
        .and_where(Expr::col((Entity, Column::Kind)).is_in([
            RetentionEvent::Demoted.as_db_str(),
            RetentionEvent::Folded.as_db_str(),
        ]))
        .and_where(Expr::exists(superseded).not());
    events
}

/// Records in ordinary use for the whole period, declared about during it, and never declared to have changed a decision in it.
///
/// A record nothing was declared about is unrecorded rather than unused, so it is no candidate.
/// A demotion, fold, restore or review starts the period again, so time out of ordinary use never counts.
async fn demotion_candidates(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    query: &CandidateQuery,
    quiet_days: u32,
) -> Result<Vec<RetentionCandidate>, YorishiroError> {
    let since: DateTime<Utc> = crate::data::time::now() - Duration::days(i64::from(quiet_days));
    let declared = || {
        Query::select()
            .expr(Expr::val(1))
            .from(entity_reference_counts::Entity)
            .and_where(
                Expr::col((
                    entity_reference_counts::Entity,
                    entity_reference_counts::Column::EntityId,
                ))
                .equals((entity_entities::Entity, entity_entities::Column::Id)),
            )
            .and_where(
                Expr::col((
                    entity_reference_counts::Entity,
                    entity_reference_counts::Column::LastAt,
                ))
                .gte(since),
            )
            .to_owned()
    };
    let decided = declared()
        .and_where(
            Expr::col((
                entity_reference_counts::Entity,
                entity_reference_counts::Column::Outcome,
            ))
            .eq(ReferenceOutcome::ChangedDecision.as_db_str()),
        )
        .to_owned();
    let events = || {
        Query::select()
            .expr(Expr::val(1))
            .from(Entity)
            .and_where(
                Expr::col((Entity, Column::EntityId))
                    .equals((entity_entities::Entity, entity_entities::Column::Id)),
            )
            .to_owned()
    };
    let recently_kept = events()
        .and_where(Expr::col((Entity, Column::CreatedAt)).gte(since))
        .to_owned();
    let out_of_use = left_ordinary_use(events());
    let mut select = entity_entities::Entity::find()
        .filter(entity_entities::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_entities::Column::DeletedAt.is_null())
        .filter(entity_entities::Column::CreatedAt.lte(since))
        .filter(Expr::exists(declared()))
        .filter(Expr::exists(decided).not())
        .filter(Expr::exists(recently_kept).not())
        .filter(Expr::exists(out_of_use).not());
    if let Some(entity_type) = &query.entity_type {
        select = select.filter(entity_entities::Column::EntityType.eq(entity_type));
    }
    let rows: Vec<(Uuid, String)> = select
        .order_by_asc(entity_entities::Column::CreatedAt)
        .order_by_asc(entity_entities::Column::Id)
        .select_only()
        .column(entity_entities::Column::Id)
        .column(entity_entities::Column::EntityType)
        .limit(query.page.limit())
        .offset(query.page.offset())
        .into_tuple()
        .all(conn)
        .await
        .internal()?;
    Ok(rows
        .into_iter()
        .map(|(entity_id, entity_type)| RetentionCandidate {
            entity_id,
            entity_type,
            state: RetentionState::Active,
            reasons: vec![format!(
                "declared about in the last {quiet_days} days with no changed decision"
            )],
        })
        .collect())
}

/// Demoted and folded records that have been missed, come up again, or depend on records that changed.
///
/// Only signals newer than the demotion, and newer than any dismissal, count.
async fn restore_candidates(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    query: &CandidateQuery,
) -> Result<Vec<RetentionCandidate>, YorishiroError> {
    let ids: BTreeSet<Uuid> = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Kind.eq(RetentionEvent::Demoted.as_db_str()))
        .select_only()
        .column(Column::EntityId)
        .into_tuple::<Uuid>()
        .all(conn)
        .await
        .internal()?
        .into_iter()
        .collect();
    let histories = history(conn, workspace_id, ids.iter().copied().collect()).await?;
    let mut live = entity_entities::Entity::find()
        .filter(entity_entities::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_entities::Column::DeletedAt.is_null())
        .filter(entity_entities::Column::Id.is_in(ids));
    if let Some(entity_type) = &query.entity_type {
        live = live.filter(entity_entities::Column::EntityType.eq(entity_type));
    }
    let records = live
        .order_by_asc(entity_entities::Column::Id)
        .all(conn)
        .await
        .internal()?;

    let mut candidates = Vec::new();
    for record in records {
        let entries = histories.get(&record.id).map_or(&[][..], Vec::as_slice);
        let state = state_of(entries);
        if state == RetentionState::Active {
            continue;
        }
        let at = |event: RetentionEvent| {
            entries
                .iter()
                .rev()
                .find(|entry| entry.kind == event.as_db_str())
                .map(|entry| entry.created_at.with_timezone(&Utc))
        };
        let Some(demoted) = at(RetentionEvent::Demoted) else {
            continue;
        };
        let since =
            at(RetentionEvent::Dismissed).map_or(demoted, |dismissed| Ord::max(dismissed, demoted));
        let mut reasons: Vec<String> = entries
            .iter()
            .filter(|entry| {
                entry.kind == RetentionEvent::Needed.as_db_str()
                    && entry.created_at.with_timezone(&Utc) > since
            })
            .map(|entry| format!("needed: {}", entry.reason))
            .collect();
        signals(conn, workspace_id, record.id, since, &mut reasons).await?;
        if !reasons.is_empty() {
            candidates.push(RetentionCandidate {
                entity_id: record.id,
                entity_type: record.entity_type,
                state,
                reasons,
            });
        }
    }
    Ok(candidates
        .into_iter()
        .skip(usize::try_from(query.page.offset()).unwrap_or(usize::MAX))
        .take(usize::try_from(query.page.limit()).unwrap_or(usize::MAX))
        .collect())
}

/// The record coming up again, and a record it relates to changing, both after `since`.
async fn signals(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    since: DateTime<Utc>,
    reasons: &mut Vec<String>,
) -> Result<(), YorishiroError> {
    let again = entity_reference_counts::Entity::find()
        .filter(entity_reference_counts::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_reference_counts::Column::EntityId.eq(entity_id))
        .filter(entity_reference_counts::Column::LastAt.gt(since))
        .filter(entity_reference_counts::Column::Outcome.ne(ReferenceOutcome::Ignored.as_db_str()))
        .all(conn)
        .await
        .internal()?;
    let scenes: BTreeSet<String> = again
        .into_iter()
        .map(|row| format!("{} in {}", row.outcome, row.scene))
        .collect();
    reasons.extend(
        scenes
            .into_iter()
            .map(|seen| format!("came up again: {seen}")),
    );

    let targets: Vec<Uuid> = entity_relations::Entity::find()
        .filter(entity_relations::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_relations::Column::SourceId.eq(entity_id))
        .select_only()
        .column(entity_relations::Column::TargetId)
        .into_tuple()
        .all(conn)
        .await
        .internal()?;
    let changed: Vec<(
        Uuid,
        Option<sea_orm::prelude::DateTimeWithTimeZone>,
        sea_orm::prelude::DateTimeWithTimeZone,
    )> = entity_entities::Entity::find()
        .filter(entity_entities::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_entities::Column::Id.is_in(targets))
        .select_only()
        .column(entity_entities::Column::Id)
        .column(entity_entities::Column::StaleBasis)
        .column(entity_entities::Column::UpdatedAt)
        .into_tuple()
        .all(conn)
        .await
        .internal()?;
    // Changes only in fields marked `x-stale: false` do not move the basis, so they raise nothing.
    reasons.extend(
        changed
            .into_iter()
            .filter(|(_, basis, updated)| basis.unwrap_or(*updated).with_timezone(&Utc) > since)
            .map(|(target, ..)| format!("related record {target} changed")),
    );
    Ok(())
}
