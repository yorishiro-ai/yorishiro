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
/// How long a fallback that already has results waits for the report.
const FALLBACK_READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
/// The newest trail rows examined of each kind, so a busy workspace costs no more than a quiet one.
const EVENT_LIMIT: u64 = 500;
const QUERY_JOB: &str = "query_embedding";
const DISPATCH_EVENT: &str = "dispatch.publish";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HealthState {
    Healthy,
    /// The last successful query took more than half of the time a search waits.
    Slow,
    /// The latest query failed or the queue did not accept it.
    Failing,
    /// The latest query outlasted the time its search waited.
    TimingOut,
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
    /// Queries the queue accepted that no worker has started.
    queries_not_started: u64,
    /// Queries whose submission the queue refused or did not confirm.
    queries_not_accepted: u64,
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
    /// Queries that outlasted the time their search waited. Always zero for documents.
    timed_out: u64,
    last_success_at: Option<DateTime<Utc>>,
    last_success_latency_ms: Option<i64>,
    max_latency_ms: Option<i64>,
    last_failure_at: Option<DateTime<Utc>>,
    /// The error code of the last failure, such as `provider_busy` or `provider_unavailable`.
    last_failure_code: Option<String>,
    last_timeout_at: Option<DateTime<Utc>>,
    /// True when the window holds more rows than were examined, so the counts are lower bounds.
    truncated: bool,
}

impl JobFigures {
    /// `events` run newest first, so the first of a kind is the latest.
    fn of(events: &[api_events::Model]) -> Self {
        let mut figures = Self::default();
        for event in events
            .iter()
            .filter(|event| event.phase == TrailPhase::Completed.as_db_str())
        {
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

    fn time_out(&mut self, at: DateTime<Utc>) {
        self.timed_out += 1;
        self.last_timeout_at = self.last_timeout_at.max(Some(at));
    }
}

const fn is_truncated(events: &[api_events::Model]) -> bool {
    events.len() as u64 >= EVENT_LIMIT
}

/// What the query trail says beyond its finished attempts.
struct Submissions {
    not_started: u64,
    not_accepted: u64,
    last_not_accepted_at: Option<DateTime<Utc>>,
    /// A query is past its deadline, unstarted, and nothing has finished since it was sent.
    unanswered: bool,
}

/// Adds the queries that timed out to `queries` and returns what happened to the submissions.
/// `recent` are the newest attempts; `sampled_attempts` are those of the sampled submissions, so none of them loses its attempt.
fn submissions(
    queries: &mut JobFigures,
    recent: &[api_events::Model],
    sampled_attempts: &[api_events::Model],
    dispatches: &[api_events::Model],
    now: DateTime<Utc>,
) -> Submissions {
    let mut latest_finished = None;
    for event in recent
        .iter()
        .filter(|event| event.phase == TrailPhase::Completed.as_db_str())
    {
        let at = event.created_at.to_utc();
        latest_finished = latest_finished.max(Some(at));
        // The worker reports a result nobody was still waiting for as cancelled.
        if event.outcome.as_deref() == Some(TrailOutcome::Cancelled.as_db_str()) {
            queries.time_out(at);
        }
    }
    let mut started = std::collections::HashSet::new();
    let mut finished = std::collections::HashMap::new();
    for event in sampled_attempts {
        let Some(job_id) = event.job_id else { continue };
        started.insert(job_id);
        if event.phase == TrailPhase::Completed.as_db_str() {
            let at = event.created_at.to_utc();
            let answered = event.resources[0]["detail"]["answered_ms"]
                .as_i64()
                .and_then(DateTime::from_timestamp_millis)
                .unwrap_or(at);
            let failed = !matches!(
                event.outcome.as_deref().map(TrailOutcome::from_db_str),
                Some(Some(TrailOutcome::Success | TrailOutcome::Cancelled))
            );
            finished.insert(job_id, (at, answered, failed));
        }
    }
    let mut seen = Submissions {
        not_started: 0,
        not_accepted: 0,
        last_not_accepted_at: None,
        unanswered: false,
    };
    for event in dispatches {
        // Only a query submission records the deadline its caller waits until.
        let Some(deadline) = event.resources[0]["detail"]["deadline_ms"]
            .as_i64()
            .and_then(DateTime::from_timestamp_millis)
        else {
            continue;
        };
        let Some(job_id) = event.job_id else { continue };
        let at = event.created_at.to_utc();
        if event.outcome.as_deref() != Some(TrailOutcome::Success.as_db_str()) {
            seen.not_accepted += 1;
            seen.last_not_accepted_at = seen.last_not_accepted_at.max(Some(at));
        } else if !started.contains(&job_id) {
            seen.not_started += 1;
            seen.unanswered |= now >= deadline && latest_finished.is_none_or(|done| done < at);
        } else {
            match finished.get(&job_id) {
                // A failure that arrived late outlasted the caller too; a success was stored while the caller waited.
                // The row's own time orders it against `last_failure_at`, which the same row sets.
                Some(&(at, answered, true)) if answered > deadline => queries.time_out(at),
                None if now >= deadline => queries.time_out(deadline),
                _ => {}
            }
        }
    }
    queries.truncated |= is_truncated(dispatches);
    seen
}

fn state_of(queries: &JobFigures, seen: &Submissions, query_timeout_ms: u64) -> HealthState {
    if seen.unanswered {
        return HealthState::NotPickedUp;
    }
    let success = queries.last_success_at;
    let failure = queries.last_failure_at.max(seen.last_not_accepted_at);
    let timeout = queries.last_timeout_at;
    if timeout.is_some() && timeout >= success && timeout >= failure {
        HealthState::TimingOut
    } else if failure.is_some() && failure >= success {
        HealthState::Failing
    } else if let Some(latency) = queries.last_success_latency_ms {
        if u64::try_from(latency).unwrap_or(0) > query_timeout_ms / 2 {
            HealthState::Slow
        } else {
            HealthState::Healthy
        }
    } else {
        HealthState::Unknown
    }
}

/// The newest rows of one event name in the window.
async fn newest(
    ctx: &AppContext,
    workspace_id: Uuid,
    since: DateTime<chrono::FixedOffset>,
    select: sea_orm::Select<api_events::Entity>,
    name: &str,
) -> Result<Vec<api_events::Model>, YorishiroError> {
    select
        .filter(api_events::Column::WorkspaceId.eq(workspace_id))
        .filter(api_events::Column::CreatedAt.gte(since))
        .filter(api_events::Column::EventName.eq(name))
        .order_by_desc(api_events::Column::CreatedAt)
        .order_by_desc(api_events::Column::Id)
        .limit(EVENT_LIMIT)
        .all(&ctx.db)
        .await
        .internal()
}

pub(crate) async fn health_for_actor(
    ctx: &AppContext,
    actor: &AuthContext,
) -> Result<EmbeddingHealth, YorishiroError> {
    let workspace_id = read_workspace(&ctx.db, actor, Action::SearchEntities).await?;
    observe(ctx, workspace_id).await
}

/// The report a fallback carries, left out if it cannot be read so the results found are still returned.
pub(super) async fn observe_for_fallback(
    ctx: &AppContext,
    workspace_id: Uuid,
) -> Option<EmbeddingHealth> {
    match tokio::time::timeout(FALLBACK_READ_LIMIT, observe(ctx, workspace_id)).await {
        Ok(Ok(report)) => Some(report),
        Ok(Err(error)) => {
            tracing::warn!(%workspace_id, %error, "could not read embedding health");
            None
        }
        Err(_) => {
            tracing::warn!(%workspace_id, "reading embedding health took too long");
            None
        }
    }
}

/// The caller must already hold permission to search `workspace_id`.
async fn observe(ctx: &AppContext, workspace_id: Uuid) -> Result<EmbeddingHealth, YorishiroError> {
    let now = crate::data::time::now();
    let query_timeout_ms = crate::data::settings::configured(ctx)
        .internal()?
        .embedding
        .query_timeout_ms;
    let since =
        crate::data::time::database_instant(now - chrono::Duration::seconds(WINDOW_SECONDS));
    let documents = newest(
        ctx,
        workspace_id,
        since,
        api_events::Entity::find(),
        EmbeddingSyncArgs::JOB_NAME,
    )
    .await?;
    // Document dispatches name a lifecycle row and query dispatches do not, so documents cannot crowd queries out.
    let lifecycles = sea_orm::QueryTrait::into_query(
        queue_job_lifecycles::Entity::find()
            .select_only()
            .column(queue_job_lifecycles::Column::Id)
            .filter(queue_job_lifecycles::Column::WorkspaceId.eq(workspace_id)),
    );
    let dispatches = newest(
        ctx,
        workspace_id,
        since,
        api_events::Entity::find().filter(api_events::Column::JobId.not_in_subquery(lifecycles)),
        DISPATCH_EVENT,
    )
    .await?;

    let recent = newest(
        ctx,
        workspace_id,
        since,
        api_events::Entity::find(),
        QUERY_JOB,
    )
    .await?;
    // The newest attempts can miss a sampled submission's, so those are also read by job.
    let sampled_attempts = api_events::Entity::find()
        .filter(api_events::Column::WorkspaceId.eq(workspace_id))
        .filter(api_events::Column::CreatedAt.gte(since))
        .filter(api_events::Column::EventName.eq(QUERY_JOB))
        .filter(api_events::Column::JobId.is_in(dispatches.iter().filter_map(|event| event.job_id)))
        .all(&ctx.db)
        .await
        .internal()?;

    let mut queries = JobFigures {
        truncated: is_truncated(&recent),
        ..JobFigures::of(&recent)
    };
    let seen = submissions(
        &mut queries,
        &recent,
        &sampled_attempts,
        &dispatches,
        now.to_utc(),
    );
    let state = state_of(&queries, &seen, query_timeout_ms);
    let documents = JobFigures {
        truncated: is_truncated(&documents),
        ..JobFigures::of(&documents)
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
        queries_not_started: seen.not_started,
        queries_not_accepted: seen.not_accepted,
        documents,
        pending_documents,
        failed_documents,
    })
}
