//! What the server observed of embedding in one workspace.
//! The server never calls a provider itself, so this reads what workers recorded in the audit trail and the queue.

use chrono::{DateTime, Utc};
use loco_rs::app::AppContext;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::Serialize;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{api_events, queue_job_lifecycles};
use crate::models::access_keys::AuthContext;
use crate::models::api_events::{TrailOutcome, TrailPhase};
use crate::models::iam::{access::read_workspace, policy::Action};
use crate::models::queue_job_lifecycles::LifecycleStatus;
use crate::workers::embedding_sync::EmbeddingSyncArgs;

const WINDOW_SECONDS: i64 = 3600;
/// The newest trail rows examined, so a busy workspace costs no more than a quiet one.
const EVENT_LIMIT: u64 = 500;
const QUERY_JOB: &str = "query_embedding";
const DISPATCH_EVENT: &str = "dispatch.publish";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HealthState {
    Healthy,
    /// The last successful query took more than half of the time a search waits.
    Slow,
    /// The last finished query failed.
    Failing,
    /// A query has waited longer than a search does and no worker has started it.
    NotPickedUp,
    /// Nothing was observed in the window, so health cannot be told.
    Unknown,
}

#[derive(Clone, Serialize, schemars::JsonSchema)]
pub(crate) struct EmbeddingHealth {
    workspace_id: Uuid,
    checked_at: DateTime<Utc>,
    /// How far back the query and document figures look.
    window_seconds: i64,
    state: HealthState,
    /// How long a semantic search waits for its query embedding.
    query_timeout_ms: u64,
    queries: JobFigures,
    /// Queries sent to the queue that no worker has started.
    queries_not_started: u64,
    documents: JobFigures,
    /// Document embedding jobs queued or running now.
    pending_documents: u64,
    /// Documents missing from semantic search because their embedding failed; `list_failed_embeddings` names them.
    failed_documents: u64,
}

/// Finished attempts of one kind of embedding job in the window.
#[derive(Clone, Default, Serialize, schemars::JsonSchema)]
struct JobFigures {
    succeeded: u64,
    failed: u64,
    last_success_at: Option<DateTime<Utc>>,
    last_success_latency_ms: Option<i64>,
    max_latency_ms: Option<i64>,
    last_failure_at: Option<DateTime<Utc>>,
    /// The error code of the last failure, such as `provider_busy` or `provider_unavailable`.
    last_failure_code: Option<String>,
}

impl JobFigures {
    /// `events` run newest first, so the first of a kind is the latest.
    fn of(events: &[api_events::Model], name: &str) -> Self {
        let mut figures = Self::default();
        for event in events.iter().filter(|event| {
            event.event_name == name && event.phase == TrailPhase::Completed.as_db_str()
        }) {
            let at = event.created_at.to_utc();
            figures.max_latency_ms = figures.max_latency_ms.max(event.latency_ms);
            if event.outcome.as_deref() == Some(TrailOutcome::Success.as_db_str()) {
                figures.succeeded += 1;
                if figures.last_success_at.is_none() {
                    figures.last_success_at = Some(at);
                    figures.last_success_latency_ms = event.latency_ms;
                }
            } else if event.outcome.as_deref() != Some(TrailOutcome::Cancelled.as_db_str()) {
                figures.failed += 1;
                if figures.last_failure_at.is_none() {
                    figures.last_failure_at = Some(at);
                    figures.last_failure_code.clone_from(&event.error_code);
                }
            }
        }
        figures
    }
}

pub(crate) async fn health_for_actor(
    ctx: &AppContext,
    actor: &AuthContext,
) -> Result<EmbeddingHealth, YorishiroError> {
    let workspace_id = read_workspace(&ctx.db, actor, Action::SearchEntities).await?;
    observe(ctx, workspace_id).await
}

/// The caller must already hold permission to search `workspace_id`.
pub(super) async fn observe(
    ctx: &AppContext,
    workspace_id: Uuid,
) -> Result<EmbeddingHealth, YorishiroError> {
    let now = crate::data::time::now();
    let query_timeout_ms = crate::data::settings::configured(ctx)
        .internal()?
        .embedding
        .query_timeout_ms;
    let since =
        crate::data::time::database_instant(now - chrono::Duration::seconds(WINDOW_SECONDS));
    let events = api_events::Entity::find()
        .filter(api_events::Column::WorkspaceId.eq(workspace_id))
        .filter(api_events::Column::CreatedAt.gte(since))
        .filter(api_events::Column::EventName.is_in([
            QUERY_JOB,
            DISPATCH_EVENT,
            EmbeddingSyncArgs::JOB_NAME,
        ]))
        .order_by_desc(api_events::Column::CreatedAt)
        .order_by_desc(api_events::Column::Id)
        .limit(EVENT_LIMIT)
        .all(&ctx.db)
        .await
        .internal()?;

    let queries = JobFigures::of(&events, QUERY_JOB);
    let documents = JobFigures::of(&events, EmbeddingSyncArgs::JOB_NAME);
    let started: std::collections::HashSet<Uuid> = events
        .iter()
        .filter(|event| event.event_name == QUERY_JOB)
        .filter_map(|event| event.job_id)
        .collect();
    let overdue =
        chrono::Duration::milliseconds(i64::try_from(query_timeout_ms).unwrap_or(i64::MAX));
    // A query publishes under its request ID, which is also its job ID; document dispatches name a lifecycle instead.
    let not_started: Vec<&api_events::Model> = events
        .iter()
        .filter(|event| event.event_name == DISPATCH_EVENT && is_query_dispatch(event))
        .filter(|event| event.job_id.is_some_and(|id| !started.contains(&id)))
        .collect();

    let latest_finished = queries.last_success_at.max(queries.last_failure_at);
    let waiting_unanswered = not_started.iter().any(|event| {
        let at = event.created_at.to_utc();
        now.signed_duration_since(at) > overdue && latest_finished.is_none_or(|done| done < at)
    });
    let state = if waiting_unanswered {
        HealthState::NotPickedUp
    } else if queries.last_failure_at.is_some()
        && queries.last_failure_at >= queries.last_success_at
    {
        HealthState::Failing
    } else if let Some(latency) = queries.last_success_latency_ms {
        if u64::try_from(latency).unwrap_or(0) > query_timeout_ms / 2 {
            HealthState::Slow
        } else {
            HealthState::Healthy
        }
    } else {
        HealthState::Unknown
    };

    let pending_documents = queue_job_lifecycles::Entity::find()
        .filter(queue_job_lifecycles::Column::WorkspaceId.eq(workspace_id))
        .filter(queue_job_lifecycles::Column::JobName.eq(EmbeddingSyncArgs::JOB_NAME))
        .filter(queue_job_lifecycles::Column::Status.is_in(LifecycleStatus::IN_FLIGHT))
        .count(&ctx.db)
        .await
        .internal()?;
    let tenant_id =
        crate::models::workspace_workspaces::get_workspace_tenant(&ctx.db, workspace_id).await?;
    let txn = crate::db::begin_workspace(ctx, tenant_id, workspace_id).await?;
    let revision =
        crate::models::workspace_workspaces::embedding_revision(&txn, workspace_id).await?;
    let failed_documents =
        crate::models::entity_embeddings::count_failed_embeddings(&txn, workspace_id, revision)
            .await?;
    txn.commit().await.internal()?;

    Ok(EmbeddingHealth {
        workspace_id,
        checked_at: now.to_utc(),
        window_seconds: WINDOW_SECONDS,
        state,
        query_timeout_ms,
        queries,
        queries_not_started: not_started.len() as u64,
        documents,
        pending_documents,
        failed_documents,
    })
}

fn is_query_dispatch(event: &api_events::Model) -> bool {
    event.resources[0]["detail"]["dispatch_id"]
        .as_str()
        .is_some_and(|id| event.job_id.is_some_and(|job| job.to_string() == id))
}
