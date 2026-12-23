//! The `entity_reference_counts` table: declared evidence of how records were used, per scene, outcome and actor.
//!
//! A record with no row is unrecorded, not unused: nothing here is inferred from reads that were not declared.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, sea_query::OnConflict,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};

pub use crate::models::_entities::entity_reference_counts::{ActiveModel, Entity, Model};

use crate::models::db_enum::db_enum;

crate::models::stamped::stamped_behavior!(id, created, updated);

db_enum! {
    /// What happened to a returned record.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub enum ReferenceOutcome {
        /// The record came back from a search or recall.
        Returned = "returned",
        /// Someone opened the record.
        Opened = "opened",
        /// The record was used in the answer or the work.
        Used = "used",
        /// The record changed a decision.
        ChangedDecision = "changed_decision",
        /// The record was seen and passed over.
        Ignored = "ignored",
    }
}

/// The declared evidence for one record.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct ReferenceSummary {
    pub entity_id: Uuid,
    /// One entry per outcome that was ever declared; empty means nothing was recorded.
    pub outcomes: Vec<OutcomeCount>,
    /// The last time the record was used or changed a decision.
    pub last_used_at: Option<DateTime<Utc>>,
}

/// One outcome's count and last time.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct OutcomeCount {
    pub outcome: ReferenceOutcome,
    pub count: i64,
    pub last_at: DateTime<Utc>,
}

/// One declaration, as the model takes it.
pub struct ReferenceInput {
    pub entity_id: Uuid,
    /// One word naming the scene, such as `chat` or `search`.
    pub scene: String,
    pub outcome: ReferenceOutcome,
    /// The record version the caller saw, when it knows it.
    pub version: Option<i32>,
}

/// The most declarations one call may carry.
pub const MAX_REFERENCES: usize = 100;

/// Records a batch of declarations, counting them per record, scene, outcome and actor.
///
/// The actor is the access key that declared them, so two agents in one workspace stay apart.
pub(crate) async fn record_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    references: Vec<ReferenceInput>,
) -> Result<(), YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    if references.is_empty() || references.len() > MAX_REFERENCES {
        return Err(YorishiroError::ValidationFailed {
            message: format!("declare between 1 and {MAX_REFERENCES} references"),
            details: vec![],
            hint: "split a larger batch into several calls".into(),
        });
    }
    if let Some(bad) = references
        .iter()
        .find(|reference| reference.scene.split_whitespace().count() != 1)
    {
        return Err(YorishiroError::ValidationFailed {
            message: format!("scene '{}' is not one word", bad.scene),
            details: vec![],
            hint: "use a single word such as 'chat' or 'search'".into(),
        });
    }

    // A selected workspace wins; otherwise the first record names it.
    let target = actor.workspace_id.map_or(
        WorkspaceTarget::Entity(references[0].entity_id),
        WorkspaceTarget::Workspace,
    );

    WorkspaceSession::run(
        ctx,
        actor.clone(),
        target,
        Some(Action::RecordEntityReference),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            let actor_id = session.ctx.access_key_id;
            let ids: HashSet<Uuid> = references
                .iter()
                .map(|reference| reference.entity_id)
                .collect();
            require_records(txn, workspace_id, &ids).await?;
            for reference in references {
                upsert(txn, workspace_id, actor_id, reference).await?;
            }
            Ok(())
        },
    )
    .await
}

/// The greater of the stored and the incoming value of `column`, where `EXCLUDED` is the incoming row.
fn later_of(conn: &impl ConnectionTrait, column: &str) -> sea_orm::sea_query::SimpleExpr {
    use sea_orm::sea_query::Expr;

    let sql = if crate::db::is_postgres(conn) {
        format!("GREATEST(entity_reference_counts.{column}, EXCLUDED.{column})")
    } else {
        format!("MAX({column}, excluded.{column})")
    };
    Expr::cust(sql)
}

/// Refuses the call unless every ID is a live record of the workspace.
///
/// A batch read resolves one workspace, so an ID outside it is not found rather than empty, which would depend on the order of the IDs.
async fn require_records(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    ids: &HashSet<Uuid>,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_entities::{Column, Entity};

    let found = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .filter(Column::Id.is_in(ids.iter().copied()))
        .count(conn)
        .await
        .internal()?;
    if usize::try_from(found).unwrap_or(usize::MAX) != ids.len() {
        return Err(YorishiroError::not_found(
            "every referenced record must be a live record of this workspace",
        ));
    }
    Ok(())
}

/// Adds one declaration to its counter.
async fn upsert(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    actor_id: Uuid,
    reference: ReferenceInput,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_reference_counts::Column;
    use sea_orm::sea_query::Expr;

    let now = crate::data::time::now();
    // A concurrent declaration can commit out of order, so the stored times only move forward.
    let keep_last_at = later_of(conn, "last_at");
    let keep_updated_at = later_of(conn, "updated_at");
    let version_if_later = Expr::cust(
        "CASE WHEN entity_reference_counts.last_at < EXCLUDED.last_at THEN EXCLUDED.last_version ELSE entity_reference_counts.last_version END",
    );
    Entity::insert(ActiveModel {
        id: ActiveValue::Set(crate::db::new_id()),
        workspace_id: ActiveValue::Set(workspace_id),
        entity_id: ActiveValue::Set(reference.entity_id),
        scene: ActiveValue::Set(reference.scene),
        outcome: ActiveValue::Set(reference.outcome.as_db_str().to_owned()),
        actor_id: ActiveValue::Set(actor_id),
        count: ActiveValue::Set(1),
        last_version: ActiveValue::Set(reference.version),
        last_at: ActiveValue::Set(now.into()),
        created_at: ActiveValue::Set(now.into()),
        updated_at: ActiveValue::Set(now.into()),
    })
    .on_conflict(
        OnConflict::columns([
            Column::EntityId,
            Column::Scene,
            Column::Outcome,
            Column::ActorId,
        ])
        .value(
            Column::Count,
            Expr::cust("entity_reference_counts.count + 1"),
        )
        .value(Column::LastAt, keep_last_at)
        .value(Column::LastVersion, version_if_later)
        .value(Column::UpdatedAt, keep_updated_at)
        .to_owned(),
    )
    .exec_without_returning(conn)
    .await
    .internal()?;
    Ok(())
}

/// Reads one record's summary.
pub(crate) async fn summary_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_id: Uuid,
) -> Result<ReferenceSummary, YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    WorkspaceSession::read(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Action::GetEntityReferenceSummary,
        async |session| {
            let workspace_id = session.workspace_id()?;
            require_records(session.txn(), workspace_id, &HashSet::from([entity_id])).await?;
            Ok(summarize(session.txn(), workspace_id, &[entity_id])
                .await?
                .remove(0))
        },
    )
    .await
}

/// Reads many records' summaries, one per requested ID.
pub(crate) async fn summaries_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    entity_ids: Vec<Uuid>,
) -> Result<Vec<ReferenceSummary>, YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    if entity_ids.is_empty() || entity_ids.len() > MAX_REFERENCES {
        return Err(YorishiroError::ValidationFailed {
            message: format!("read between 1 and {MAX_REFERENCES} records"),
            details: vec![],
            hint: "split a larger set into several calls".into(),
        });
    }
    // A selected workspace wins; otherwise the first record names it.
    let target = actor.workspace_id.map_or(
        WorkspaceTarget::Entity(entity_ids[0]),
        WorkspaceTarget::Workspace,
    );

    WorkspaceSession::read(
        ctx,
        actor.clone(),
        target,
        Action::GetEntityReferenceSummary,
        async |session| {
            let workspace_id = session.workspace_id()?;
            let ids: HashSet<Uuid> = entity_ids.iter().copied().collect();
            require_records(session.txn(), workspace_id, &ids).await?;
            summarize(session.txn(), workspace_id, &entity_ids).await
        },
    )
    .await
}

/// Counts per outcome, summed over actors, for each requested record.
async fn summarize(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_ids: &[Uuid],
) -> Result<Vec<ReferenceSummary>, YorishiroError> {
    use crate::models::_entities::entity_reference_counts::Column;

    let rows = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EntityId.is_in(entity_ids.iter().copied()))
        .order_by_asc(Column::EntityId)
        .order_by_asc(Column::Outcome)
        .all(conn)
        .await
        .internal()?;

    let mut by_entity: BTreeMap<Uuid, BTreeMap<ReferenceOutcome, (i64, DateTime<Utc>)>> =
        BTreeMap::new();
    for row in rows {
        let outcome = ReferenceOutcome::from_db_str(&row.outcome).ok_or_else(|| {
            YorishiroError::Internal(format!("unknown reference outcome: {}", row.outcome).into())
        })?;
        let entry = by_entity
            .entry(row.entity_id)
            .or_default()
            .entry(outcome)
            .or_insert_with(|| (0, row.last_at.into()));
        entry.0 += row.count;
        entry.1 = entry.1.max(row.last_at.into());
    }

    Ok(entity_ids
        .iter()
        .map(|entity_id| {
            let outcomes = by_entity.get(entity_id).cloned().unwrap_or_default();
            let last_used_at = outcomes
                .iter()
                .filter(|(outcome, _)| {
                    matches!(
                        outcome,
                        ReferenceOutcome::Used | ReferenceOutcome::ChangedDecision
                    )
                })
                .map(|(_, (_, at))| *at)
                .max();
            ReferenceSummary {
                entity_id: *entity_id,
                outcomes: outcomes
                    .into_iter()
                    .map(|(outcome, (count, last_at))| OutcomeCount {
                        outcome,
                        count,
                        last_at,
                    })
                    .collect(),
                last_used_at,
            }
        })
        .collect())
}
