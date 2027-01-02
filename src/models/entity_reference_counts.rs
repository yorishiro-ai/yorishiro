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

use crate::dtos::entity_references::ReferenceDeclaration;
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
        /// Information was extracted from the record.
        Extracted = "extracted",
        /// The record was compared against the current question or work.
        Compared = "compared",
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
    /// How many times the record was declared returned: the denominator of `use_rate`.
    pub returned_count: i64,
    /// How many times it was declared used or changed a decision.
    pub used_count: i64,
    /// `used_count` over `returned_count`; absent when the record was never declared returned.
    /// It can exceed 1 when a record is used without having been declared returned.
    pub use_rate: Option<f64>,
    /// Declared outcomes by scene and declaring access key. These are not scene arrival counts.
    pub by_scene: BTreeMap<String, BTreeMap<Uuid, Vec<OutcomeCount>>>,
}

/// One outcome's count and last time.
#[derive(Clone, serde::Serialize, schemars::JsonSchema)]
pub struct OutcomeCount {
    pub outcome: ReferenceOutcome,
    pub count: i64,
    pub last_at: DateTime<Utc>,
}

/// The most declarations one call may carry.
pub const MAX_REFERENCES: usize = 100;

const BIND_CHUNK: usize = 10_000;

/// Records a batch of declarations, counting them per record, scene, outcome and actor.
///
/// The actor is the access key that declared them, so two agents in one workspace stay apart.
pub(crate) async fn record_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    references: Vec<ReferenceDeclaration>,
    arrival_id: Option<Uuid>,
) -> Result<(), YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    if (references.is_empty() && arrival_id.is_none()) || references.len() > MAX_REFERENCES {
        return Err(YorishiroError::invalid_input(
            format!("declare between 1 and {MAX_REFERENCES} references"),
            "split a larger batch into several calls",
        ));
    }
    // Surrounding whitespace stays accepted here: existing callers already send it.
    if let Some(bad) = references
        .iter()
        .find(|reference| reference.scene.split_whitespace().count() != 1)
    {
        return Err(YorishiroError::invalid_input(
            format!("scene '{}' is not one word", bad.scene),
            "use a single word such as 'chat' or 'search'",
        ));
    }

    // A selected workspace wins; otherwise the first record names it.
    let target = match (actor.workspace_id, references.first()) {
        (Some(workspace_id), _) => WorkspaceTarget::Workspace(workspace_id),
        (None, Some(reference)) => WorkspaceTarget::Entity(reference.entity_id),
        (None, None) => WorkspaceTarget::Workspace(
            crate::models::iam::access::select_workspace(
                &ctx.db,
                actor,
                Action::RecordEntityReference,
            )
            .await?,
        ),
    };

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
            if let Some(arrival_id) = arrival_id
                && crate::models::scene_arrivals::declare(
                    txn,
                    workspace_id,
                    arrival_id,
                    &references,
                )
                .await?
            {
                return Ok(());
            }
            for reference in references {
                upsert(txn, workspace_id, actor_id, reference).await?;
            }
            Ok(())
        },
    )
    .await
}

/// The greater of the stored and the incoming value of `column`, where `excluded` is the incoming row.
/// `sea-query` writes `GREATEST` on PostgreSQL and `MAX` on SQLite.
fn later_of(
    column: crate::models::_entities::entity_reference_counts::Column,
) -> sea_orm::sea_query::Expr {
    use sea_orm::sea_query::{Alias, Expr, Func};

    Func::greatest([
        Expr::col((Entity, column)),
        Expr::col((Alias::new("excluded"), column)),
    ])
    .into()
}

/// Refuses the call unless every ID is a live record of the workspace.
///
/// A batch read resolves one workspace, so an ID outside it is not found rather than empty, which would depend on the order of the IDs.
pub(crate) async fn require_records(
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
    reference: ReferenceDeclaration,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::entity_reference_counts::Column;
    use sea_orm::sea_query::{Expr, ExprTrait};

    let now = crate::data::time::now();
    // A concurrent declaration can commit out of order, so the stored times only move forward.
    let keep_last_at = later_of(Column::LastAt);
    let keep_updated_at = later_of(Column::UpdatedAt);
    let incoming = |column| Expr::col((sea_orm::sea_query::Alias::new("excluded"), column));
    let version_if_later = Expr::case(
        Expr::col((Entity, Column::LastAt)).lt(incoming(Column::LastAt)),
        incoming(Column::LastVersion),
    )
    .finally(Expr::col((Entity, Column::LastVersion)));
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
        .value(Column::Count, Expr::col((Entity, Column::Count)).add(1))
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

/// Which records' summaries to read.
pub enum SummarySelection {
    /// These records, one summary each, in the order given.
    Ids(Vec<Uuid>),
    /// A page of the workspace's live records, narrowed by what was declared about them.
    Inventory(InventoryQuery),
}

/// Narrows the workspace's live records by their declared references.
pub struct InventoryQuery {
    pub entity_type: Option<String>,
    /// Only records with no declaration of any kind.
    pub never_referenced: bool,
    /// Only records not used, and not the reason for a changed decision, since this time; records never used qualify.
    pub last_used_before: Option<DateTime<Utc>>,
    pub page: crate::models::pagination::ListParams,
}

/// The live records an inventory selects, newest first: all of them without a limit.
async fn inventory_ids(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    query: &InventoryQuery,
) -> Result<Vec<Uuid>, YorishiroError> {
    use crate::models::_entities::entity_entities::{Column, Entity as Entities};
    use crate::models::_entities::entity_reference_counts::{
        Column as CountColumn, Entity as Counts,
    };
    use sea_orm::sea_query::{Expr, Query};
    use sea_orm::{QuerySelect, sea_query::ExprTrait};

    let mut select = Entities::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null());
    if let Some(entity_type) = &query.entity_type {
        select = select.filter(Column::EntityType.eq(entity_type.clone()));
    }
    let declared_for_entity = || {
        Query::select()
            .expr(Expr::val(1))
            .from(Counts)
            .and_where(Expr::col((Counts, CountColumn::EntityId)).equals((Entities, Column::Id)))
            .to_owned()
    };
    if query.never_referenced {
        select = select.filter(Expr::exists(declared_for_entity()).not());
    }
    if let Some(since) = query.last_used_before {
        let used_since = declared_for_entity()
            .and_where(Expr::col((Counts, CountColumn::Outcome)).is_in([
                ReferenceOutcome::Used.as_db_str(),
                ReferenceOutcome::ChangedDecision.as_db_str(),
            ]))
            .and_where(Expr::col((Counts, CountColumn::LastAt)).gte(since))
            .to_owned();
        select = select.filter(Expr::exists(used_since).not());
    }
    select
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .select_only()
        .column(Column::Id)
        .limit(query.page.limit())
        .offset(query.page.offset())
        .into_tuple::<Uuid>()
        .all(conn)
        .await
        .internal()
}

/// Reads many records' summaries: the ones named, or a page of the workspace's records narrowed by what was declared about them.
pub(crate) async fn summaries_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    selection: SummarySelection,
) -> Result<Vec<ReferenceSummary>, YorishiroError> {
    use crate::models::iam::{access::WorkspaceTarget, policy::Action, session::WorkspaceSession};

    let entity_ids = match selection {
        SummarySelection::Ids(ids) => ids,
        SummarySelection::Inventory(query) => {
            let workspace_id = crate::models::iam::access::read_workspace(
                &ctx.db,
                actor,
                Action::GetEntityReferenceSummary,
            )
            .await?;
            // One snapshot, so the records selected and the summaries read for them describe the same state.
            return WorkspaceSession::snapshot_read(
                ctx,
                actor.clone(),
                WorkspaceTarget::Workspace(workspace_id),
                Action::GetEntityReferenceSummary,
                async |session| {
                    let ids = inventory_ids(session.txn(), workspace_id, &query).await?;
                    summarize(session.txn(), workspace_id, &ids).await
                },
            )
            .await;
        }
    };

    if entity_ids.is_empty() || entity_ids.len() > MAX_REFERENCES {
        return Err(YorishiroError::invalid_input(
            format!("read between 1 and {MAX_REFERENCES} records"),
            "split a larger set into several calls",
        ));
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

    let mut rows = Vec::new();
    // An inventory can name more records than one statement can bind.
    for chunk in entity_ids.chunks(BIND_CHUNK) {
        rows.extend(
            Entity::find()
                .filter(Column::WorkspaceId.eq(workspace_id))
                .filter(Column::EntityId.is_in(chunk.iter().copied()))
                .order_by_asc(Column::EntityId)
                .order_by_asc(Column::Outcome)
                .all(conn)
                .await
                .internal()?,
        );
    }

    let mut by_entity: BTreeMap<Uuid, ReferenceBreakdown> = BTreeMap::new();
    for row in rows {
        let outcome = ReferenceOutcome::from_db_str(&row.outcome).ok_or_else(|| {
            YorishiroError::Internal(format!("unknown reference outcome: {}", row.outcome).into())
        })?;
        let breakdown = by_entity.entry(row.entity_id).or_default();
        let last_at = row.last_at.with_timezone(&Utc);
        let entry = breakdown.totals.entry(outcome).or_insert((0, last_at));
        entry.0 += row.count;
        entry.1 = entry.1.max(last_at);
        breakdown
            .by_scene
            .entry(row.scene)
            .or_default()
            .entry(row.actor_id)
            .or_default()
            .push(OutcomeCount {
                outcome,
                count: row.count,
                last_at,
            });
    }

    Ok(entity_ids
        .iter()
        .map(|entity_id| {
            let ReferenceBreakdown {
                totals: outcomes,
                by_scene,
            } = by_entity.get(entity_id).cloned().unwrap_or_default();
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
            let count_of = |wanted: &[ReferenceOutcome]| -> i64 {
                outcomes
                    .iter()
                    .filter(|(outcome, _)| wanted.contains(outcome))
                    .map(|(_, (count, _))| *count)
                    .sum()
            };
            let returned_count = count_of(&[ReferenceOutcome::Returned]);
            let used_count = count_of(&[ReferenceOutcome::Used, ReferenceOutcome::ChangedDecision]);
            #[expect(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
            let use_rate =
                (returned_count > 0).then_some(used_count as f64 / returned_count as f64);
            ReferenceSummary {
                entity_id: *entity_id,
                returned_count,
                used_count,
                use_rate,
                by_scene,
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

#[derive(Clone, Default)]
struct ReferenceBreakdown {
    totals: BTreeMap<ReferenceOutcome, (i64, DateTime<Utc>)>,
    by_scene: BTreeMap<String, BTreeMap<Uuid, Vec<OutcomeCount>>>,
}
