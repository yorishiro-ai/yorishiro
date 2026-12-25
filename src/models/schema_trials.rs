//! The `schema_trials` table: types and choices tried before the schema adopts them.
//!
//! A trial changes no schema and no record.
//! Recording a sighting says where the existing classification did not fit and why, and a trial seen in more than one scene becomes a candidate to adopt.
//! Deciding records the outcome only; the schema itself is changed with `update_schema`.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect,
    sea_query::{ExprTrait, OnConflict},
};
use uuid::Uuid;

use super::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};
use super::schema_trial_sightings as sightings;
use crate::error::{OptionExt, ResultExt, YorishiroError};

pub use super::_entities::schema_trials::{ActiveModel, Column, Entity, Model};
use crate::models::db_enum::db_enum;

crate::models::stamped::stamped_behavior!(id, created, updated);

/// Sightings from this many different scenes make a trial a candidate to adopt.
pub const RECURRENCE_SCENES: usize = 2;
const MAX_NAME_CHARS: usize = 128;
const MAX_TEXT_CHARS: usize = 2000;

db_enum! {
    /// Where a trial stands.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrialStatus {
        /// Still being watched.
        Trial = "trial",
        /// Decided to adopt it.
        Adopted = "adopted",
        /// Set aside and kept, so a later recurrence is visible.
        Shelved = "shelved",
    }
}

/// What is being tried: a type, a field of a type, or one choice of a field.
pub struct TrialInput {
    pub entity_type: String,
    pub field: Option<String>,
    pub choice: Option<String>,
    pub description: Option<String>,
    pub scene: String,
    pub reason: String,
    /// A record that showed the gap.
    pub entity_id: Option<Uuid>,
}

/// One reason the existing classification did not fit, with how often and where it was given.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct TrialReason {
    pub reason: String,
    pub count: u64,
    pub scenes: BTreeSet<String>,
    /// Records named as showing this gap.
    pub entity_ids: BTreeSet<Uuid>,
    pub last_at: DateTime<Utc>,
}

/// A trial and the evidence gathered for it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct TrialSummary {
    pub trial_id: Uuid,
    pub entity_type: String,
    /// Absent when a whole type is on trial.
    pub field: Option<String>,
    /// Absent unless one choice of a field is on trial.
    pub choice: Option<String>,
    pub description: Option<String>,
    pub status: TrialStatus,
    pub decision_reason: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub sighting_count: u64,
    /// The different scenes that gave a sighting.
    pub scene_count: usize,
    /// True once sightings come from two or more scenes.
    pub recurred: bool,
    pub reasons: Vec<TrialReason>,
    pub created_at: DateTime<Utc>,
}

/// Narrows the list of trials.
pub struct TrialQuery {
    pub status: Option<TrialStatus>,
    pub entity_type: Option<String>,
    /// Keep only trials that did, or did not, recur.
    pub recurred: Option<bool>,
    pub page: crate::models::pagination::ListParams,
}

fn refuse(message: impl Into<String>, hint: impl Into<String>) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: message.into(),
        details: vec![],
        hint: hint.into(),
    }
}

fn require_text(name: &str, value: &str, max: usize) -> Result<(), YorishiroError> {
    if value.trim().is_empty() || value.chars().count() > max {
        return Err(refuse(
            format!("{name} must hold 1 to {max} characters"),
            format!("shorten or fill in {name}"),
        ));
    }
    Ok(())
}

/// Drops surrounding whitespace, so one subject or scene is not counted twice for how it was typed.
fn trimmed(input: TrialInput) -> TrialInput {
    let trim = |value: String| value.trim().to_owned();
    TrialInput {
        entity_type: trim(input.entity_type),
        field: input.field.map(trim),
        choice: input.choice.map(trim),
        description: input.description.map(trim),
        scene: trim(input.scene),
        reason: trim(input.reason),
        entity_id: input.entity_id,
    }
}

fn validate(input: &TrialInput) -> Result<(), YorishiroError> {
    require_text("entity_type", &input.entity_type, MAX_NAME_CHARS)?;
    for (name, value) in [("field", &input.field), ("choice", &input.choice)] {
        if let Some(value) = value {
            require_text(name, value, MAX_NAME_CHARS)?;
        }
    }
    if input.choice.is_some() && input.field.is_none() {
        return Err(refuse(
            "a choice needs the field it belongs to",
            "pass field together with choice",
        ));
    }
    if let Some(description) = &input.description {
        require_text("description", description, MAX_TEXT_CHARS)?;
    }
    if input.scene.split_whitespace().count() != 1 {
        return Err(refuse(
            format!("scene '{}' is not one word", input.scene),
            "use a single word such as 'chat' or 'search'",
        ));
    }
    require_text("scene", &input.scene, MAX_NAME_CHARS)?;
    require_text("reason", &input.reason, MAX_TEXT_CHARS)
}

/// Records one sighting, creating the trial on its first one.
///
/// A sighting on an adopted or shelved trial is counted and leaves the decision as it is, so a recurrence shows without reopening anything by itself.
pub(crate) async fn record_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    input: TrialInput,
) -> Result<TrialSummary, YorishiroError> {
    let input = trimmed(input);
    validate(&input)?;
    let workspace_id =
        super::iam::access::read_workspace(&ctx.db, actor, Action::RecordEntityReference).await?;
    WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Workspace(workspace_id),
        Some(Action::RecordEntityReference),
        async |session| {
            let txn = session.txn();
            if let Some(entity_id) = input.entity_id {
                require_record(txn, workspace_id, entity_id).await?;
            }
            let trial = find_or_create(txn, workspace_id, &input).await?;
            sightings::Entity::insert(sightings::ActiveModel {
                id: ActiveValue::Set(crate::db::new_id()),
                workspace_id: ActiveValue::Set(workspace_id),
                trial_id: ActiveValue::Set(trial.id),
                scene: ActiveValue::Set(input.scene.clone()),
                reason: ActiveValue::Set(input.reason.clone()),
                entity_id: ActiveValue::Set(input.entity_id),
                actor_id: ActiveValue::Set(session.ctx.access_key_id),
                created_at: ActiveValue::Set(crate::data::time::now().into()),
            })
            .exec_without_returning(txn)
            .await
            .internal()?;
            Ok(summarize(txn, workspace_id, vec![trial]).await?.remove(0))
        },
    )
    .await
}

async fn require_record(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<(), YorishiroError> {
    use super::_entities::entity_entities::{Column, Entity};
    let found = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(entity_id))
        .filter(Column::DeletedAt.is_null())
        .count(conn)
        .await
        .internal()?;
    if found == 0 {
        return Err(YorishiroError::not_found(format!(
            "entity '{entity_id}' is not a live record of this workspace"
        )));
    }
    Ok(())
}

async fn find_or_create(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    input: &TrialInput,
) -> Result<Model, YorishiroError> {
    let field = input.field.clone().unwrap_or_default();
    let choice = input.choice.clone().unwrap_or_default();
    let now = crate::data::time::now();
    Entity::insert(ActiveModel {
        id: ActiveValue::Set(crate::db::new_id()),
        workspace_id: ActiveValue::Set(workspace_id),
        entity_type: ActiveValue::Set(input.entity_type.clone()),
        field: ActiveValue::Set(field.clone()),
        choice: ActiveValue::Set(choice.clone()),
        description: ActiveValue::Set(input.description.clone()),
        status: ActiveValue::Set(TrialStatus::Trial.as_db_str().to_owned()),
        decision_reason: ActiveValue::Set(None),
        decided_at: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now.into()),
        updated_at: ActiveValue::Set(now.into()),
    })
    // A concurrent first sighting of the same subject keeps the row that arrived first.
    .on_conflict(
        OnConflict::columns([
            Column::WorkspaceId,
            Column::EntityType,
            Column::Field,
            Column::Choice,
        ])
        .do_nothing()
        .to_owned(),
    )
    .try_insert()
    .exec_without_returning(conn)
    .await
    .internal()?;
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityType.eq(&input.entity_type))
        .filter(Column::Field.eq(field))
        .filter(Column::Choice.eq(choice))
        .one(conn)
        .await
        .internal()?
        .ok_or_else(|| sea_orm::DbErr::Custom("the trial was not stored".into()))
        .internal()
}

/// Lists trials, newest first, with their evidence.
pub(crate) async fn list_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    query: TrialQuery,
) -> Result<Vec<TrialSummary>, YorishiroError> {
    let workspace_id =
        super::iam::access::read_workspace(&ctx.db, actor, Action::GetSchema).await?;
    WorkspaceSession::snapshot_read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Workspace(workspace_id),
        Action::GetSchema,
        async |session| {
            let txn = session.txn();
            let mut select = Entity::find()
                .filter(Column::WorkspaceId.eq(workspace_id))
                .order_by_desc(Column::CreatedAt)
                .order_by_desc(Column::Id);
            if let Some(status) = query.status {
                select = select.filter(Column::Status.eq(status.as_db_str()));
            }
            if let Some(entity_type) = &query.entity_type {
                select = select.filter(Column::EntityType.eq(entity_type));
            }
            if let Some(recurred) = query.recurred {
                let repeated = sea_orm::sea_query::Query::select()
                    .column(sightings::Column::TrialId)
                    .from(sightings::Entity)
                    .and_where(sightings::Column::WorkspaceId.eq(workspace_id))
                    .group_by_col(sightings::Column::TrialId)
                    .and_having(
                        sea_orm::sea_query::Expr::col(sightings::Column::Scene)
                            .count_distinct()
                            .gte(RECURRENCE_SCENES as u64),
                    )
                    .to_owned();
                select = select.filter(if recurred {
                    Column::Id.in_subquery(repeated)
                } else {
                    Column::Id.not_in_subquery(repeated)
                });
            }
            let trials = select
                .limit(query.page.limit())
                .offset(query.page.offset())
                .all(txn)
                .await
                .internal()?;
            summarize(txn, workspace_id, trials).await
        },
    )
    .await
}

/// Records what was decided about a trial, or puts it back on trial.
pub(crate) async fn decide_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    trial_id: Uuid,
    status: TrialStatus,
    reason: String,
) -> Result<TrialSummary, YorishiroError> {
    require_text("reason", &reason, MAX_TEXT_CHARS)?;
    let workspace_id =
        super::iam::access::read_workspace(&ctx.db, actor, Action::UpdateSchema).await?;
    WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Workspace(workspace_id),
        Some(Action::UpdateSchema),
        async |session| {
            let txn = session.txn();
            let trial = Entity::find_by_id(trial_id)
                .filter(Column::WorkspaceId.eq(workspace_id))
                .one(txn)
                .await
                .internal()?
                .or_not_found(format!("trial {trial_id} not found"))?;
            let mut active: ActiveModel = trial.into();
            active.status = ActiveValue::Set(status.as_db_str().to_owned());
            active.decision_reason = ActiveValue::Set(Some(reason.trim().to_owned()));
            active.decided_at = ActiveValue::Set(
                (status != TrialStatus::Trial).then(|| crate::data::time::now().into()),
            );
            let trial = active.update(txn).await.internal()?;
            Ok(summarize(txn, workspace_id, vec![trial]).await?.remove(0))
        },
    )
    .await
}

/// Builds each trial's summary from one read of all their sightings.
async fn summarize(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    trials: Vec<Model>,
) -> Result<Vec<TrialSummary>, YorishiroError> {
    let found = sightings::Entity::find()
        .filter(sightings::Column::WorkspaceId.eq(workspace_id))
        .filter(sightings::Column::TrialId.is_in(trials.iter().map(|trial| trial.id)))
        .order_by_asc(sightings::Column::CreatedAt)
        .all(conn)
        .await
        .internal()?;
    let mut by_trial: BTreeMap<Uuid, Vec<sightings::Model>> = BTreeMap::new();
    for sighting in found {
        by_trial
            .entry(sighting.trial_id)
            .or_default()
            .push(sighting);
    }
    trials
        .into_iter()
        .map(|trial| {
            let seen = by_trial.remove(&trial.id).unwrap_or_default();
            summary(trial, &seen)
        })
        .collect()
}

fn summary(trial: Model, seen: &[sightings::Model]) -> Result<TrialSummary, YorishiroError> {
    let scenes: BTreeSet<&str> = seen
        .iter()
        .map(|sighting| sighting.scene.as_str())
        .collect();
    let mut reasons: BTreeMap<&str, TrialReason> = BTreeMap::new();
    for sighting in seen {
        let at = sighting.created_at.with_timezone(&Utc);
        let entry = reasons
            .entry(&sighting.reason)
            .or_insert_with(|| TrialReason {
                reason: sighting.reason.clone(),
                count: 0,
                scenes: BTreeSet::new(),
                entity_ids: BTreeSet::new(),
                last_at: at,
            });
        entry.count += 1;
        entry.scenes.insert(sighting.scene.clone());
        entry.entity_ids.extend(sighting.entity_id);
        entry.last_at = Ord::max(entry.last_at, at);
    }
    let mut reasons: Vec<TrialReason> = reasons.into_values().collect();
    reasons.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));
    Ok(TrialSummary {
        trial_id: trial.id,
        entity_type: trial.entity_type,
        field: Some(trial.field).filter(|field| !field.is_empty()),
        choice: Some(trial.choice).filter(|choice| !choice.is_empty()),
        description: trial.description,
        status: TrialStatus::from_db_str(&trial.status)
            .ok_or_else(|| sea_orm::DbErr::Custom(format!("bad trial status {}", trial.status)))
            .internal()?,
        decision_reason: trial.decision_reason,
        decided_at: trial.decided_at.map(|at| at.with_timezone(&Utc)),
        sighting_count: seen.len() as u64,
        scene_count: scenes.len(),
        recurred: scenes.len() >= RECURRENCE_SCENES,
        reasons,
        created_at: trial.created_at.with_timezone(&Utc),
    })
}
