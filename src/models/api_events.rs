//! The durable, append-only trail of every REST request and MCP call.
//!
//! A write leaves a `started` row once it has an identity, before it runs.
//! Every call leaves a `completed` row when it ends, unless it is anonymous and no tenant can be resolved for it: those go to the log only. The rows of one call share a `request_id`.
//! A `started` row with no `completed` row marks a write that was interrupted, and whose it was.
//! The application only appends and lists rows.
//! They hold identifiers and outcomes only: no credentials, bodies, query values or tool arguments.

pub use crate::models::_entities::api_events::{ActiveModel, Entity, Model};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, DbBackend, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait, entity::prelude::*,
};

use crate::error::{ResultExt, YorishiroError};
use crate::models::access_keys::AuthContext;
use crate::models::system_maintenance::MaintenanceMode;

crate::models::stamped::stamped_behavior!(ordered_id, created);

use crate::models::db_enum::db_enum;

db_enum! {
    /// Whether a row marks a call starting or ending. Matches `phase`'s CHECK constraint.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrailPhase {
        Started = "started",
        Completed = "completed",
    }
}

db_enum! {
    /// How a call or job attempt ended. Matches `outcome`'s CHECK constraint.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrailOutcome {
        Success = "success",
        Failed = "failed",
        Denied = "denied",
        Cancelled = "cancelled",
        Unavailable = "unavailable",
    }
}

db_enum! {
    /// What carried the call. `transport` is a plain column.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrailTransport {
        Rest = "rest",
        Mcp = "mcp",
        McpHttp = "mcp_http",
        Job = "job",
        Task = "task",
    }
}

db_enum! {
    /// Who a row says acted. Matches `identity_type`'s CHECK constraint.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TrailIdentity {
        Anonymous = "anonymous",
        AccessKey = "access_key",
        Service = "service",
        Operator = "operator",
    }
}

/// What narrows a listing of the trail.
#[derive(Default)]
pub(crate) struct Filter<'a> {
    pub request_id: Option<&'a str>,
    pub correlation_id: Option<&'a str>,
    pub resource: Option<&'a str>,
    pub before: Option<Uuid>,
}

/// What a call is, known before it is authenticated.
#[derive(Clone)]
pub(crate) struct Call {
    pub request_id: String,
    pub transport: TrailTransport,
    pub event_name: String,
    pub read_only: bool,
    pub source_ip: Option<String>,
    pub user_agent: String,
    /// What the call named, already reduced to identifiers and paging numbers by [`identifiers`].
    pub parameters: serde_json::Value,
}

/// How a call ended, with whoever it was authenticated as.
pub(crate) struct Completion {
    pub caller: Option<AuthContext>,
    /// The tenant when the call had no authenticated caller, such as an anonymous exchange.
    pub tenant_id: Option<Uuid>,
    pub permissions: Vec<String>,
    pub outcome: TrailOutcome,
    pub status_code: Option<i64>,
    pub latency_ms: i64,
    pub resources: Vec<serde_json::Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

impl Call {
    fn active(&self) -> ActiveModel {
        ActiveModel {
            request_id: Set(self.request_id.clone()),
            transport: Set(self.transport.as_db_str().to_owned()),
            event_name: Set(self.event_name.clone()),
            read_only: Set(self.read_only),
            source_ip: Set(self.source_ip.clone()),
            user_agent: Set(self.user_agent.chars().take(256).collect()),
            identity_type: Set(TrailIdentity::Anonymous.as_db_str().to_owned()),
            correlation_id: Set(self.request_id.clone()),
            resources: Set(serde_json::json!([])),
            request_parameters: Set(self.parameters.clone()),
            permissions: Set(serde_json::json!([])),
            ..Default::default()
        }
    }

    /// Records that an authenticated write is about to run, so an interrupted write still belongs to a tenant.
    pub(crate) async fn authenticated(
        &self,
        db: &DatabaseConnection,
        actor: &AuthContext,
    ) -> Result<(), YorishiroError> {
        ActiveModel {
            phase: Set(TrailPhase::Started.as_db_str().to_owned()),
            tenant_id: Set(Some(actor.tenant_id)),
            access_key_id: Set(Some(actor.access_key_id)),
            user_id: Set(actor.user_id),
            workspace_id: Set(actor.workspace_id),
            caller: Set(Some(actor.yrn())),
            identity_type: Set(TrailIdentity::AccessKey.as_db_str().to_owned()),
            ..self.active()
        }
        .insert(db)
        .await
        .internal()?;
        Ok(())
    }

    /// Records how the call ended.
    pub(crate) async fn finish(
        &self,
        db: &DatabaseConnection,
        completion: &Completion,
    ) -> Result<(), YorishiroError> {
        let caller = completion.caller.as_ref();
        ActiveModel {
            phase: Set(TrailPhase::Completed.as_db_str().to_owned()),
            tenant_id: Set(caller.map(|actor| actor.tenant_id).or(completion.tenant_id)),
            access_key_id: Set(caller.map(|actor| actor.access_key_id)),
            user_id: Set(caller.and_then(|actor| actor.user_id)),
            workspace_id: Set(caller.and_then(|actor| actor.workspace_id)),
            caller: Set(caller.map(AuthContext::yrn)),
            identity_type: Set(if caller.is_some() {
                TrailIdentity::AccessKey
            } else {
                TrailIdentity::Anonymous
            }
            .as_db_str()
            .to_owned()),
            resources: Set(serde_json::json!(completion.resources)),
            error_code: Set(completion.error_code.clone()),
            error_message: Set(completion.error_message.clone()),
            permissions: Set(serde_json::json!(completion.permissions)),
            outcome: Set(Some(completion.outcome.as_db_str().to_owned())),
            status_code: Set(completion
                .status_code
                .and_then(|code| i32::try_from(code).ok())),
            latency_ms: Set(Some(completion.latency_ms)),
            ..self.active()
        }
        .insert(db)
        .await
        .internal()?;
        Ok(())
    }
}

impl Call {
    /// The end of a background job, recorded under the request that started it.
    pub(crate) const fn job(
        request_id: String,
        job_id: Uuid,
        job_name: String,
        workspace_id: Option<Uuid>,
        outcome: Option<TrailOutcome>,
        attempt: Option<i32>,
    ) -> JobEnd {
        JobEnd {
            request_id,
            job_id,
            job_name,
            workspace_id,
            outcome,
            attempt,
            latency_ms: None,
            invoked_by: None,
            resources: serde_json::json!([]),
            error: None,
        }
    }
}

/// How a background job ended.
pub(crate) struct JobEnd {
    request_id: String,
    job_id: Uuid,
    job_name: String,
    workspace_id: Option<Uuid>,
    /// `None` for the row that marks an attempt starting.
    outcome: Option<TrailOutcome>,
    attempt: Option<i32>,
    latency_ms: Option<i64>,
    invoked_by: Option<String>,
    resources: serde_json::Value,
    error: Option<(String, String)>,
}

impl JobEnd {
    pub(crate) fn with_latency(mut self, elapsed: std::time::Duration) -> Self {
        self.latency_ms = Some(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX));
        self
    }

    pub(crate) fn with_invoker(mut self, invoked_by: Option<String>) -> Self {
        self.invoked_by = invoked_by;
        self
    }

    /// The code and fixed description of the error the attempt ended with.
    pub(crate) fn with_error(mut self, error: Option<(String, String)>) -> Self {
        self.error = error;
        self
    }

    /// Names the YRNs or identifiers the row is about, such as the entities a job failed on.
    pub(crate) fn with_resources(mut self, resources: serde_json::Value) -> Self {
        self.resources = resources;
        self
    }

    pub(crate) async fn append(self, db: &impl ConnectionTrait) -> Result<(), YorishiroError> {
        let tenant_id = match self.workspace_id {
            Some(workspace_id) => {
                crate::models::workspace_workspaces::Entity::find_by_id(workspace_id)
                    .one(db)
                    .await
                    .internal()?
                    .map(|workspace| workspace.tenant_id)
            }
            None => None,
        };
        ActiveModel {
            invoked_by: Set(self.invoked_by),
            correlation_id: Set(self.request_id.clone()),
            request_id: Set(self.request_id),
            phase: Set(if self.outcome.is_some() {
                TrailPhase::Completed
            } else {
                TrailPhase::Started
            }
            .as_db_str()
            .to_owned()),
            identity_type: Set(TrailIdentity::Service.as_db_str().to_owned()),
            caller: Set(Some(format!("yrn:yorishiro:service/{}", self.job_name))),
            resources: Set(self.resources),
            request_parameters: Set(serde_json::json!({})),
            attempt: Set(self.attempt),
            latency_ms: Set(self.latency_ms),
            error_code: Set(self
                .error
                .as_ref()
                .map(|error| error.0.clone())
                .or_else(|| {
                    self.outcome
                        .filter(|outcome| *outcome != TrailOutcome::Success)
                        .map(|outcome| outcome.as_db_str().to_owned())
                })),
            error_message: Set(self.error.map(|error| error.1)),
            tenant_id: Set(tenant_id),
            workspace_id: Set(self.workspace_id),
            job_id: Set(Some(self.job_id)),
            transport: Set(TrailTransport::Job.as_db_str().to_owned()),
            event_name: Set(self.job_name),
            read_only: Set(false),
            user_agent: Set(String::new()),
            permissions: Set(serde_json::json!([])),
            outcome: Set(self.outcome.map(|outcome| outcome.as_db_str().to_owned())),
            ..Default::default()
        }
        .insert(db)
        .await
        .internal()?;
        Ok(())
    }
}

impl Model {
    /// Lists the newest rows for an operator, including rows whose tenant no longer exists.
    /// `before` names a row of the same tenant, and only the rows older than it are returned.
    pub async fn list_for_operator(
        db: &DatabaseConnection,
        tenant_id: Option<Uuid>,
        limit: u64,
        before: Option<Uuid>,
    ) -> Result<Vec<Self>, DbErr> {
        use crate::models::_entities::api_events::Column;

        let scope =
            tenant_id.map_or_else(|| Column::TenantId.is_null(), |id| Column::TenantId.eq(id));
        let mut query = Entity::find().filter(scope.clone());
        if let Some(before) = before {
            let row = Entity::find_by_id(before)
                .filter(scope)
                .one(db)
                .await?
                .ok_or_else(|| DbErr::RecordNotFound("before names no trail row".into()))?;
            query = query.filter(older_than(&row));
        }
        query
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .limit(limit)
            .all(db)
            .await
    }

    /// The tenant's trail, most recent first, optionally narrowed to one request.
    pub(crate) async fn list_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
        params: crate::models::pagination::ListParams,
        filter: Filter<'_>,
    ) -> Result<Vec<Self>, YorishiroError> {
        use crate::models::_entities::api_events::Column;
        use crate::models::iam::{
            access,
            policy::{Action, Resource},
        };
        // A listing writes nothing, so it must not hold SQLite's write lock while it reads the whole trail.
        let txn = db.begin().await.internal()?;
        access::require_iam_action(
            &txn,
            actor,
            Action::ListApiEvents,
            Resource::Tenant {
                tenant_id: actor.tenant_id,
            },
        )
        .await?;
        let mut query = Entity::find().filter(Column::TenantId.eq(actor.tenant_id));
        if let Some(before) = filter.before {
            let row = Entity::find_by_id(before)
                .filter(Column::TenantId.eq(actor.tenant_id))
                .one(&txn)
                .await
                .internal()?
                .ok_or_else(|| YorishiroError::not_found("api event was not found"))?;
            query = query.filter(older_than(&row));
        }
        if let Some(request_id) = filter.request_id {
            query = query.filter(Column::RequestId.eq(request_id));
        }
        if let Some(correlation_id) = filter.correlation_id {
            query = query.filter(Column::CorrelationId.eq(correlation_id));
        }
        if let Some(resource) = filter.resource {
            // SeaQuery does not express the backend JSON traversal with bound variables.
            let predicate = match txn.get_database_backend() {
                DbBackend::Postgres => {
                    "jsonb_path_exists(resources, '$[*].detail.* ? (@.type() == \"string\" && @ == $id)', jsonb_build_object('id', CAST($1 AS text)))"
                }
                _ => {
                    "EXISTS (SELECT 1 FROM json_each(resources) AS resource, json_each(resource.value, '$.detail') AS detail WHERE detail.type = 'text' AND detail.atom = ?)"
                }
            };
            query = query.filter(Expr::cust_with_values(format!("({predicate})"), [resource]));
        }
        let events = query
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .limit(params.limit())
            .offset(params.offset())
            .all(&txn)
            .await
            .internal()?;
        txn.commit().await.internal()?;
        Ok(events)
    }
}

/// The rows that sort after `row` in a newest-first listing.
fn older_than(row: &Model) -> Condition {
    use crate::models::_entities::api_events::Column;

    Condition::any()
        .add(Column::CreatedAt.lt(row.created_at))
        .add(
            Condition::all()
                .add(Column::CreatedAt.eq(row.created_at))
                .add(Column::Id.lt(row.id)),
        )
}

/// Notes an IAM or tenant change on the call that made it, so its completed row names what changed.
pub(crate) fn record(
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
    detail: &serde_json::Value,
) -> Result<(), YorishiroError> {
    actor.user_id.ok_or(YorishiroError::Unauthenticated)?;
    crate::controllers::middleware::access_log::noted(action, detail);
    Ok(())
}

/// Deletes the trail rows older than `cutoff` and returns how many went.
pub(crate) async fn purge_before(
    db: &DatabaseConnection,
    cutoff: chrono::DateTime<chrono::FixedOffset>,
) -> Result<u64, YorishiroError> {
    use crate::models::_entities::api_events::Column;
    Ok(Entity::delete_many()
        .filter(Column::CreatedAt.lt(cutoff))
        .exec(db)
        .await
        .internal()?
        .rows_affected)
}

/// One task run in the trail: a writing run leaves a `started` row before it runs, and every run leaves a `completed` row.
pub(crate) struct TaskRun {
    request_id: String,
    name: String,
    identity: TrailIdentity,
    read_only: bool,
    tenant_id: Option<Uuid>,
    workspace_id: Option<Uuid>,
    parameters: serde_json::Value,
}

impl TaskRun {
    /// Resolves what the run acts on before it runs, since a deletion removes the rows that name the tenant.
    pub(crate) async fn new(
        db: &DatabaseConnection,
        name: &str,
        identity: TrailIdentity,
        read_only: bool,
        arguments: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self, DbErr> {
        let id = |key: &str| arguments.get(key).and_then(|raw| Uuid::parse_str(raw).ok());
        let workspace_id = id("workspace_id");
        // A workspace names the tenant that owns it, so an explicit tenant_id cannot override it.
        let tenant_id = if let Some(workspace_id) = workspace_id {
            crate::models::workspace_workspaces::Entity::find_by_id(workspace_id)
                .one(db)
                .await?
                .map(|workspace| workspace.tenant_id)
        } else if let (None, Some(user_id)) = (id("tenant_id"), id("user_id")) {
            // The tenant root has no home tenant on its user row, so the membership names it.
            tenant_of_user(db, user_id).await?
        } else {
            id("tenant_id")
        };
        // Only UUID `*_id` arguments are kept, so the trail names what the task acted on without holding content.
        let values = arguments
            .iter()
            .map(|(key, value)| (key.as_str(), serde_json::Value::String(value.clone())))
            .collect::<Vec<_>>();
        let mut parameters = identifiers(values.iter().map(|(key, value)| (*key, value)));
        // A maintenance mode is one of a few fixed words, so keeping it cannot hold content.
        if let Some(mode) = arguments
            .get("mode")
            .filter(|mode| MaintenanceMode::from_db_str(mode).is_some())
        {
            parameters["mode"] = mode.as_str().into();
        }
        Ok(Self {
            request_id: crate::db::new_id().to_string(),
            name: name.to_owned(),
            identity,
            read_only,
            tenant_id,
            workspace_id,
            parameters,
        })
    }

    fn row(&self, phase: TrailPhase) -> ActiveModel {
        let caller = if self.identity == TrailIdentity::Operator {
            format!("yrn:yorishiro:operator/{}", crate::data::env::operator())
        } else {
            format!("yrn:yorishiro:service/{}", self.name)
        };
        ActiveModel {
            correlation_id: Set(self.request_id.clone()),
            request_id: Set(self.request_id.clone()),
            phase: Set(phase.as_db_str().to_owned()),
            transport: Set(TrailTransport::Task.as_db_str().to_owned()),
            event_name: Set(self.name.clone()),
            read_only: Set(self.read_only),
            user_agent: Set(String::new()),
            identity_type: Set(self.identity.as_db_str().to_owned()),
            caller: Set(Some(caller)),
            resources: Set(serde_json::json!([])),
            request_parameters: Set(self.parameters.clone()),
            tenant_id: Set(self.tenant_id),
            workspace_id: Set(self.workspace_id),
            permissions: Set(serde_json::json!([])),
            ..Default::default()
        }
    }

    /// Records that a writing run is about to start, so an interrupted run is still in the trail.
    pub(crate) async fn started(&self, db: &DatabaseConnection) -> Result<(), DbErr> {
        if self.read_only {
            return Ok(());
        }
        self.row(TrailPhase::Started).insert(db).await.map(|_| ())
    }

    pub(crate) async fn completed(
        &self,
        db: &DatabaseConnection,
        failure: Option<&loco_rs::Error>,
        latency_ms: i64,
    ) -> Result<(), DbErr> {
        ActiveModel {
            outcome: Set(Some(
                if failure.is_none() {
                    TrailOutcome::Success
                } else {
                    TrailOutcome::Failed
                }
                .as_db_str()
                .to_owned(),
            )),
            // The task's own message can carry what it was given, so the trail keeps only that it failed.
            error_code: Set(failure.map(|_| "task_failed".to_owned())),
            latency_ms: Set(Some(latency_ms)),
            ..self.row(TrailPhase::Completed)
        }
        .insert(db)
        .await
        .map(|_| ())
    }
}

async fn tenant_of_user(db: &DatabaseConnection, user_id: Uuid) -> Result<Option<Uuid>, DbErr> {
    Ok(crate::models::tenant_memberships::Entity::find()
        .filter(crate::models::_entities::tenant_memberships::Column::UserId.eq(user_id))
        .one(db)
        .await?
        .map(|membership| membership.tenant_id))
}

/// The tenant that issued the key with this public identifier, whether or not the key still works.
pub(crate) async fn tenant_of_key_id(
    db: &DatabaseConnection,
    key_id: &str,
) -> Result<Option<Uuid>, DbErr> {
    Ok(crate::models::access_keys::Entity::find()
        .filter(crate::models::_entities::access_keys::Column::KeyPrefix.eq(key_id))
        .one(db)
        .await?
        .map(|key| key.tenant_id))
}

/// The tenant a root sign-in by email is aimed at.
pub(crate) async fn tenant_of_email(
    db: &DatabaseConnection,
    email: &str,
) -> Result<Option<Uuid>, DbErr> {
    use crate::models::_entities::user_users::Column;
    use sea_orm::sea_query::{ExprTrait, Func};
    // The same match as the sign-in: a root account has no home tenant, and email case does not matter.
    let user = crate::models::user_users::Entity::find()
        .filter(Expr::expr(Func::lower(Expr::col(Column::Email))).eq(email.trim().to_lowercase()))
        .filter(Column::TenantId.is_null())
        .one(db)
        .await?;
    match user {
        Some(user) => tenant_of_user(db, user.id).await,
        None => Ok(None),
    }
}

/// `tenant_id` when such a tenant exists, so a made-up identifier names nobody's trail.
pub(crate) async fn existing_tenant(
    db: &DatabaseConnection,
    tenant_id: Uuid,
) -> Result<Option<Uuid>, DbErr> {
    Ok(crate::models::tenant_tenants::Entity::find_by_id(tenant_id)
        .one(db)
        .await?
        .map(|tenant| tenant.id))
}

/// Reduces named values to what the trail may keep: UUIDs under `*_id` keys and the paging numbers.
/// Everything else, such as entity data, query text, names and definitions, is dropped, so the trail cannot hold content.
pub(crate) fn identifiers<'a>(
    pairs: impl IntoIterator<Item = (&'a str, &'a serde_json::Value)>,
) -> serde_json::Value {
    let kept = pairs
        .into_iter()
        .filter(|(key, value)| match *key {
            "limit" | "offset" => value.is_u64(),
            key if key.ends_with("_id") => value
                .as_str()
                .is_some_and(|text| Uuid::parse_str(text).is_ok()),
            _ => false,
        })
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    serde_json::Value::Object(kept)
}
