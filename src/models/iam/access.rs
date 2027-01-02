//! Cross-table authorization decisions shared by every transport.
//! Credential verification and table mutations remain in their owning models.

use std::collections::HashMap;

use crate::dtos::iam::SimulatePrincipalPolicyResponse;
use crate::error::OptionExt;
use sea_orm::{ConnectionTrait, DatabaseTransaction, TransactionTrait};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::access_keys::AuthContext;
use crate::models::tenant_memberships;

pub(crate) async fn authorize_workspace_action(
    txn: &DatabaseTransaction,
    identity: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<Option<DatabaseTransaction>, YorishiroError> {
    let authorization = crate::db::begin_authorization(identity).await.internal()?;
    require_iam_action(
        authorization.as_ref().unwrap_or(txn),
        actor,
        action,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id: actor.require_workspace()?,
        },
    )
    .await?;
    Ok(authorization)
}

/// The workspace must exist in `tenant_id`.
/// One that is missing and one that belongs to another tenant fail the same way, so a caller cannot probe other tenants' ids.
pub(crate) async fn require_tenant_workspace(
    db: &impl ConnectionTrait,
    tenant_id: Uuid,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    match crate::models::workspace_workspaces::get_workspace_tenant(db, workspace_id).await {
        Ok(owner) if owner == tenant_id => Ok(()),
        Ok(owner) => {
            tracing::warn!(
                tenant = %crate::models::iam::policy::Resource::Tenant { tenant_id }.yrn(),
                requested = %crate::models::iam::policy::Resource::Workspace { tenant_id: owner, workspace_id }.yrn(),
                "request names a workspace of another tenant",
            );
            Err(YorishiroError::not_found("resource was not found"))
        }
        Err(YorishiroError::NotFound { .. }) => {
            Err(YorishiroError::not_found("resource was not found"))
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn check_workspace_target(
    db: &impl ConnectionTrait,
    actor: &AuthContext,
    workspace_id: Uuid,
) -> Result<Uuid, YorishiroError> {
    require_tenant_workspace(db, actor.tenant_id, workspace_id).await?;
    if actor
        .workspace_id
        .is_some_and(|selected| selected != workspace_id)
    {
        return Err(YorishiroError::not_found("resource was not found"));
    }
    Ok(workspace_id)
}

pub(crate) enum WorkspaceTarget {
    Workspace(Uuid),
    Job(Uuid),
    /// A job's snapshots, in the workspace among them that the caller may act in with this action.
    SnapshotJob(Uuid, crate::models::iam::policy::Action),
    SchemaBody(Uuid),
    Relation(Uuid),
    Entity(Uuid),
    Permission(crate::models::iam::policy::Action),
}

impl WorkspaceTarget {
    pub(crate) const fn inferred_resource(&self, actor: &AuthContext) -> bool {
        actor.workspace_id.is_none() && !matches!(self, Self::Permission(_))
    }

    /// The action that reads what this target names.
    /// A caller allowed it already knows the resource exists, so a refusal of anything else is reported as such.
    /// A job is only ever inferred for a read of that job, so it has none.
    pub(crate) const fn read_action(&self) -> Option<crate::models::iam::policy::Action> {
        use crate::models::iam::policy::Action;
        match self {
            Self::Workspace(_) => Some(Action::GetWorkspace),
            Self::SnapshotJob(..) => Some(Action::GetMigrationJob),
            Self::SchemaBody(_) => Some(Action::GetSchema),
            Self::Relation(_) => Some(Action::GetRelation),
            Self::Entity(_) => Some(Action::GetEntity),
            Self::Job(_) | Self::Permission(_) => None,
        }
    }

    pub(crate) async fn resolve(
        self,
        db: &sea_orm::DatabaseConnection,
        actor: &AuthContext,
    ) -> Result<Uuid, YorishiroError> {
        if let Some(workspace_id) = actor.workspace_id {
            return Ok(workspace_id);
        }
        match self {
            Self::SnapshotJob(id, action) => {
                use crate::models::_entities::entity_snapshots::{Column, Entity};
                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
                let workspaces = Entity::find()
                    .select_only()
                    .column(Column::WorkspaceId)
                    .distinct()
                    .filter(Column::JobId.eq(id))
                    .into_tuple::<Uuid>()
                    .all(db)
                    .await
                    .internal()?;
                let among = async |action| {
                    let permitted = match read_workspaces(db, actor, action).await {
                        Err(YorishiroError::AccessDenied { .. }) => Vec::new(),
                        permitted => permitted?,
                    };
                    Ok::<Vec<_>, YorishiroError>(
                        workspaces
                            .iter()
                            .copied()
                            .filter(|workspace| permitted.contains(workspace))
                            .collect(),
                    )
                };
                let mut matching = among(action).await?;
                if matching.is_empty() {
                    // A caller who may read the job gets the operation's own refusal, which every caller of this target checks.
                    matching = among(crate::models::iam::policy::Action::GetMigrationJob).await?;
                    // Readable in several and permitted in none: selecting a workspace cannot help.
                    if matching.len() > 1 {
                        return Err(YorishiroError::WorkspaceAccessDenied);
                    }
                }
                match matching.as_slice() {
                    [workspace] => Ok(*workspace),
                    [] => Err(YorishiroError::not_found("snapshot job was not found")),
                    _ => Err(YorishiroError::WorkspaceSelectionRequired {
                        workspaces: matching,
                    }),
                }
            }
            Self::Job(id) => {
                use sea_orm::EntityTrait;
                let record = crate::models::queue_job_lifecycles::Entity::find_by_id(id)
                    .one(db)
                    .await
                    .internal()?
                    .or_not_found("job was not found")?;
                let workspace = record
                    .workspace_id
                    .or_not_found("workspace job was not found")?;
                check_workspace_target(db, actor, workspace).await
            }
            Self::Workspace(id) => check_workspace_target(db, actor, id).await,
            Self::SchemaBody(id) => {
                crate::models::schema_bodies::workspace_for_actor(db, actor, id).await
            }
            Self::Relation(id) => {
                crate::models::entity_relations::workspace_for_actor(db, actor, id).await
            }
            Self::Entity(id) => {
                crate::models::entity_entities::workspace_for_actor(db, actor, id).await
            }
            Self::Permission(action) => select_workspace(db, actor, action).await,
        }
    }
}

pub(crate) fn hide_inferred_resource(inferred: bool, error: YorishiroError) -> YorishiroError {
    if inferred
        && matches!(
            error,
            YorishiroError::AccessDenied { .. } | YorishiroError::NotFound { .. }
        )
    {
        YorishiroError::not_found("resource was not found")
    } else {
        error
    }
}

/// Opens a write transaction on the identity connection and checks `action` on `target`; the caller does the work and commits.
pub(crate) async fn begin_authorized(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
    target: crate::models::iam::policy::Resource,
) -> Result<DatabaseTransaction, YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    require_iam_action(&txn, actor, action, target).await?;
    Ok(txn)
}

/// [`begin_authorized`] on the caller's own tenant, which is what most tenant-level operations check.
pub(crate) async fn begin_tenant(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<DatabaseTransaction, YorishiroError> {
    begin_authorized(
        db,
        actor,
        action,
        crate::models::iam::policy::Resource::Tenant {
            tenant_id: actor.tenant_id,
        },
    )
    .await
}

/// Authorizes and completes an ordinary tenant operation on the identity connection.
pub(crate) async fn run_tenant<T>(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
    op: impl AsyncFnOnce(&DatabaseTransaction) -> Result<T, YorishiroError>,
) -> Result<T, YorishiroError> {
    let txn = begin_tenant(db, actor, action).await?;
    let value = op(&txn).await?;
    txn.commit().await.internal()?;
    Ok(value)
}

pub(crate) async fn require_iam_action(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
    target: crate::models::iam::policy::Resource,
) -> Result<(), YorishiroError> {
    // Taken before the evaluation's shared hold: a shared hold cannot be upgraded, so two such requests would wait on each other.
    if action.changes_tenant() {
        crate::db::lock_tenant_membership(txn, actor.tenant_id)
            .await
            .internal()?;
    }
    IamEvaluation::load(txn, actor)
        .await?
        .require(action, target)
        .await
}

/// Like [`require_iam_action`], but a refusal is the answer `false` and is not logged as a denied request.
pub(crate) async fn permits_iam_action(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
    target: crate::models::iam::policy::Resource,
) -> Result<bool, YorishiroError> {
    IamEvaluation::load(txn, actor)
        .await?
        .permits(action, target)
        .await
}

pub(crate) async fn select_workspace(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<Uuid, YorishiroError> {
    if let Some(workspace) = actor.workspace_id {
        return Ok(workspace);
    }
    let txn = db.begin().await.internal()?;
    let evaluation = IamEvaluation::load(&txn, actor).await?;
    let workspaces = evaluation.workspace_ids(action).await?;
    txn.commit().await.internal()?;
    only_workspace(workspaces)
}

/// The one workspace a read applies to: the selected one when the caller may read it, else the only one the caller may read.
pub(crate) async fn read_workspace(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<Uuid, YorishiroError> {
    only_workspace(read_workspaces(db, actor, action).await?)
}

pub(crate) fn only_workspace(workspaces: Vec<Uuid>) -> Result<Uuid, YorishiroError> {
    match workspaces.as_slice() {
        [workspace] => Ok(*workspace),
        [] => Err(YorishiroError::WorkspaceAccessDenied),
        _ => Err(YorishiroError::WorkspaceSelectionRequired { workspaces }),
    }
}

pub(crate) async fn read_workspaces(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    action: crate::models::iam::policy::Action,
) -> Result<Vec<Uuid>, YorishiroError> {
    let txn = db.begin().await.internal()?;
    let evaluation = IamEvaluation::load(&txn, actor).await?;
    let workspaces = evaluation.selected_or_allowed(action).await?;
    txn.commit().await.internal()?;
    Ok(workspaces)
}

pub(crate) struct IamEvaluation<'a> {
    txn: &'a DatabaseTransaction,
    current: AuthContext,
    root: bool,
    policies: Vec<crate::models::iam::policy::Policy>,
    policy_names: Vec<String>,
    role: bool,
    /// The stored resource policy of each workspace of the tenant that has one.
    resource_policies: HashMap<Uuid, serde_json::Value>,
}

/// Evaluates a hypothetical request for `user_id`, or for the caller when it is absent, with the code real requests use.
pub(crate) async fn simulate_principal_policy(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Option<Uuid>,
    action: crate::models::iam::policy::Action,
    resource: Option<&str>,
) -> Result<SimulatePrincipalPolicyResponse, YorishiroError> {
    use crate::models::iam::policy::{Action, Decision, Policy, Resource};
    let txn = crate::db::begin_write(db).await.internal()?;
    require_iam_action(
        &txn,
        actor,
        Action::SimulatePrincipalPolicy,
        Resource::Tenant {
            tenant_id: actor.tenant_id,
        },
    )
    .await?;
    let tenant_id = actor.tenant_id;
    let user_id = user_id
        .or(actor.user_id)
        .ok_or(YorishiroError::Unauthenticated)?;
    if !tenant_memberships::is_member(&txn, tenant_id, user_id).await? {
        return Err(YorishiroError::not_found("user was not found"));
    }
    let target = match resource {
        None | Some("*") => {
            let tenant = Resource::Tenant { tenant_id };
            if action.applies_to(tenant) {
                tenant
            } else {
                Resource::AllWorkspaces { tenant_id }
            }
        }
        Some(yrn) => {
            let target = Resource::parse(yrn)?;
            if target.tenant_id() != tenant_id {
                return Err(YorishiroError::not_found("resource was not found"));
            }
            if !action.applies_to(target) {
                return Err(YorishiroError::invalid_input(
                    "the resource is not of the kind this action applies to",
                    "use the tenant YRN or * for tenant actions, and a workspace YRN or * for workspace actions",
                ));
            }
            if let Resource::Workspace { workspace_id, .. } = target {
                require_tenant_workspace(&txn, tenant_id, workspace_id).await?;
            }
            target
        }
    };
    if crate::models::iam_tenant_roots::Model::contains(&txn, tenant_id, user_id).await? {
        txn.commit().await.internal()?;
        return Ok(SimulatePrincipalPolicyResponse {
            decision: Decision::Allowed,
            matched_policies: Vec::new(),
        });
    }
    let effective =
        crate::models::iam_policies::Model::effective_for_user(&txn, tenant_id, user_id).await?;
    let (policies, mut names) = parse_named(effective, tenant_id)?;
    let resource = match target {
        Resource::Workspace { workspace_id, .. } => {
            crate::models::workspace_workspaces::resource_policies(&txn, tenant_id)
                .await?
                .get(&workspace_id)
                .map(|document| {
                    Policy::parse_resource(
                        &document.to_string(),
                        tenant_id,
                        workspace_id,
                        Some(user_id),
                    )
                })
                .transpose()?
        }
        _ => None,
    };
    names.push(RESOURCE_POLICY_NAME.to_owned());
    let evaluation = Policy::simulate_with(&policies, resource.as_ref(), tenant_id, action, target);
    txn.commit().await.internal()?;
    Ok(SimulatePrincipalPolicyResponse {
        decision: evaluation.decision,
        matched_policies: evaluation
            .matched
            .into_iter()
            .map(|index| names[index].clone())
            .collect(),
    })
}

/// How a decision names the target workspace's resource policy.
const RESOURCE_POLICY_NAME: &str = "workspace resource policy";

/// Parses the effective policies, keeping each name at the same position as its document.
fn parse_named(
    records: Vec<crate::models::iam_policies::EffectivePolicy>,
    tenant_id: Uuid,
) -> Result<(Vec<crate::models::iam::policy::Policy>, Vec<String>), YorishiroError> {
    let mut policies = Vec::with_capacity(records.len());
    let mut names = Vec::with_capacity(records.len());
    for record in records {
        policies.push(record.parse(tenant_id)?);
        names.push(record.name);
    }
    Ok((policies, names))
}

impl<'a> IamEvaluation<'a> {
    async fn selected_or_allowed(
        &self,
        action: crate::models::iam::policy::Action,
    ) -> Result<Vec<Uuid>, YorishiroError> {
        if let Some(workspace_id) = self.current.workspace_id {
            use crate::models::iam::policy::{Action, Resource};
            let target = Resource::Workspace {
                tenant_id: self.current.tenant_id,
                workspace_id,
            };
            if let Err(error) = self.require(action, target).await {
                if matches!(error, YorishiroError::AccessDenied { .. }) {
                    match self
                        .require_with_owner(Action::GetWorkspace, target, true)
                        .await
                    {
                        Err(YorishiroError::AccessDenied { .. }) => {
                            return Err(hide_inferred_resource(true, error));
                        }
                        result => result?,
                    }
                }
                return Err(hide_inferred_resource(
                    matches!(error, YorishiroError::NotFound { .. }),
                    error,
                ));
            }
            Ok(vec![workspace_id])
        } else {
            let workspaces = self.workspace_ids(action).await?;
            // An empty list means "nothing to show", which only a caller allowed the action may be told.
            if workspaces.is_empty() && !self.allows_anywhere(action) {
                return Err(YorishiroError::AccessDenied {
                    message: format!("no IAM policy allows {}", action.qualified()),
                    hint: "request an applicable IAM policy grant".into(),
                });
            }
            Ok(workspaces)
        }
    }

    fn allows_anywhere(&self, action: crate::models::iam::policy::Action) -> bool {
        self.root || crate::models::iam::policy::Policy::allows_somewhere(&self.policies, action)
    }
    pub(crate) async fn workspace_ids(
        &self,
        action: crate::models::iam::policy::Action,
    ) -> Result<Vec<Uuid>, YorishiroError> {
        use crate::models::_entities::workspace_workspaces::{Column, Entity};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
        let workspaces = Entity::find()
            .filter(Column::TenantId.eq(self.current.tenant_id))
            .order_by_asc(Column::Id)
            .all(self.txn)
            .await
            .internal()?;
        let mut allowed = Vec::new();
        for workspace in workspaces {
            match self
                .require_with_owner(
                    action,
                    crate::models::iam::policy::Resource::Workspace {
                        tenant_id: self.current.tenant_id,
                        workspace_id: workspace.id,
                    },
                    true,
                )
                .await
            {
                Ok(()) => allowed.push(workspace.id),
                Err(YorishiroError::AccessDenied { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(allowed)
    }

    pub(crate) async fn load(
        txn: &'a DatabaseTransaction,
        actor: &AuthContext,
    ) -> Result<Self, YorishiroError> {
        use sea_orm::EntityTrait;
        crate::db::lock_tenant_membership_shared(txn, actor.tenant_id)
            .await
            .internal()?;
        let (key, current) =
            crate::models::access_keys::Model::current_key_context(txn, actor).await?;
        if let Some(role_id) = key.role_id {
            let role = crate::models::iam_roles::Entity::find_by_id(role_id)
                .one(txn)
                .await
                .internal()?
                .filter(|role| role.tenant_id == current.tenant_id)
                .ok_or(YorishiroError::Unauthenticated)?;
            let mut policies = vec![crate::models::iam::policy::Policy::parse(
                &role.policy,
                role.tenant_id,
                |tenant, _| tenant == role.tenant_id,
            )?];
            let mut policy_names = vec![format!("IAM role {role_id}")];
            let attached = crate::models::iam_policies::Model::effective_for_role(
                txn,
                current.tenant_id,
                role_id,
            )
            .await?;
            let (attached, names) = parse_named(attached, current.tenant_id)?;
            policies.extend(attached);
            policy_names.extend(names);
            return Ok(Self {
                txn,
                current,
                root: false,
                policies,
                policy_names,
                role: true,
                resource_policies: crate::models::workspace_workspaces::resource_policies(
                    txn,
                    actor.tenant_id,
                )
                .await?,
            });
        }
        let user_id = current.user_id.ok_or(YorishiroError::Unauthenticated)?;
        let root = key.has_root_principal(txn).await?;
        let effective = if root {
            Vec::new()
        } else {
            crate::models::iam_policies::Model::effective_for_user(txn, current.tenant_id, user_id)
                .await?
        };
        let (policies, policy_names) = parse_named(effective, current.tenant_id)?;
        // The root is allowed everything, whatever a resource policy says.
        let resource_policies = if root {
            HashMap::new()
        } else {
            crate::models::workspace_workspaces::resource_policies(txn, current.tenant_id).await?
        };
        Ok(Self {
            txn,
            current,
            root,
            policies,
            policy_names,
            role: false,
            resource_policies,
        })
    }

    pub(crate) async fn require(
        &self,
        action: crate::models::iam::policy::Action,
        target: crate::models::iam::policy::Resource,
    ) -> Result<(), YorishiroError> {
        let result = self.require_with_owner(action, target, false).await;
        match &result {
            Ok(()) => crate::controllers::middleware::access_log::authorized(action, target),
            Err(YorishiroError::AccessDenied { message, .. }) => {
                crate::controllers::middleware::access_log::denied();
                let principal = self.principal_yrn().await;
                tracing::warn!(
                    caller = %self.current.yrn(),
                    principal = %principal,
                    action = %action.qualified(),
                    target = %target.yrn(),
                    reason = %message,
                    "IAM denied the request",
                );
            }
            _ => {}
        }
        result
    }

    /// Whether the caller may perform the action, without reporting a denial: for a probe whose refusal is an expected answer, not a rejected request.
    pub(crate) async fn permits(
        &self,
        action: crate::models::iam::policy::Action,
        target: crate::models::iam::policy::Resource,
    ) -> Result<bool, YorishiroError> {
        match self.require_with_owner(action, target, false).await {
            Ok(()) => Ok(true),
            Err(YorishiroError::AccessDenied { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn require_with_owner(
        &self,
        action: crate::models::iam::policy::Action,
        target: crate::models::iam::policy::Resource,
        tenant_owns_workspace: bool,
    ) -> Result<(), YorishiroError> {
        use crate::models::iam::policy::{Decision, Policy, Resource};
        if self.role && matches!(target, Resource::Tenant { .. }) {
            return Err(YorishiroError::AccessDenied {
                message: "IAM roles can only access workspace resources".into(),
                hint: "use an IAM user for tenant operations".into(),
            });
        }
        if !action.applies_to(target) {
            return Err(YorishiroError::Unauthenticated);
        }
        if let Resource::Workspace { workspace_id, .. } = target
            && self
                .current
                .workspace_id
                .is_some_and(|id| id != workspace_id)
        {
            return Err(YorishiroError::AccessDenied {
                message: "the selected workspace does not match the target workspace".into(),
                hint: "select the target workspace, or omit the selection".into(),
            });
        }
        match target {
            Resource::Tenant { tenant_id } if tenant_id == self.current.tenant_id => {}
            Resource::Workspace {
                tenant_id,
                workspace_id,
            } if tenant_id == self.current.tenant_id => {
                // A selected workspace equals the target here, and `current_context` already checked its owner.
                if !tenant_owns_workspace
                    && self.current.workspace_id.is_none()
                    && crate::models::workspace_workspaces::get_workspace_tenant(
                        self.txn,
                        workspace_id,
                    )
                    .await?
                        != tenant_id
                {
                    return Err(YorishiroError::Unauthenticated);
                }
            }
            _ => return Err(YorishiroError::Unauthenticated),
        }
        if self.root {
            return Ok(());
        }
        let resource = self.resource_policy(target)?;
        let evaluation = Policy::simulate_with(
            &self.policies,
            resource.as_ref(),
            self.current.tenant_id,
            action,
            target,
        );
        let (message, hint) = match evaluation.decision {
            Decision::Allowed => return Ok(()),
            Decision::ImplicitDeny => (
                format!(
                    "no IAM policy allows {} on {}",
                    action.qualified(),
                    target.yrn()
                ),
                "request an applicable IAM policy grant",
            ),
            Decision::ExplicitDeny => {
                let policies = evaluation
                    .matched
                    .iter()
                    .map(|&index| {
                        self.policy_names
                            .get(index)
                            .map_or(RESOURCE_POLICY_NAME, String::as_str)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    format!(
                        "IAM policy explicitly denies {} on {}: {policies}",
                        action.qualified(),
                        target.yrn()
                    ),
                    "review the denying IAM policies",
                )
            }
        };
        Err(YorishiroError::AccessDenied {
            message,
            hint: hint.into(),
        })
    }

    /// The target workspace's resource policy, as it applies to the caller.
    fn resource_policy(
        &self,
        target: crate::models::iam::policy::Resource,
    ) -> Result<Option<crate::models::iam::policy::Policy>, YorishiroError> {
        use crate::models::iam::policy::{Policy, Resource};
        let Resource::Workspace { workspace_id, .. } = target else {
            return Ok(None);
        };
        let Some(document) = self.resource_policies.get(&workspace_id) else {
            return Ok(None);
        };
        // A role session is not the user, so only `*` names it.
        let user_id = self.current.user_id.filter(|_| !self.role);
        Policy::parse_resource(
            &document.to_string(),
            self.current.tenant_id,
            workspace_id,
            user_id,
        )
        .map(Some)
    }

    /// The YRN of the user behind the credential, or of the access key when it has none.
    /// Only denials need it, so the lookup is best effort and never fails a request.
    async fn principal_yrn(&self) -> String {
        use sea_orm::EntityTrait;
        if let Some(user_id) = self.current.user_id
            && let Ok(Some(user)) = crate::models::user_users::Entity::find_by_id(user_id)
                .one(self.txn)
                .await
        {
            return user.yrn(self.current.tenant_id);
        }
        self.current.yrn()
    }
}

/// Persisted, secret-free identity and target information shared by transports.
pub struct AccessIdentity {
    pub current: AuthContext,
    pub yrn: String,
    pub workspace_name: Option<String>,
    pub tenant_name: Option<String>,
    pub tenant_root: bool,
    pub role_id: Option<Uuid>,
}

/// Resolves names and the target workspace after revalidating the credential and membership.
pub async fn identity(
    conn: &impl ConnectionTrait,
    actor: &AuthContext,
) -> Result<AccessIdentity, YorishiroError> {
    use sea_orm::EntityTrait;
    let (key, current) =
        crate::models::access_keys::Model::current_key_context(conn, actor).await?;
    let workspace = if let Some(workspace_id) = current.workspace_id {
        Some(
            crate::models::workspace_workspaces::Entity::find_by_id(workspace_id)
                .one(conn)
                .await
                .internal()?
                .filter(|workspace| workspace.tenant_id == current.tenant_id)
                .ok_or(YorishiroError::Unauthenticated)?,
        )
    } else {
        None
    };
    let tenant = crate::models::tenant_tenants::Model::find_by_id(conn, current.tenant_id).await?;
    let tenant_root = key.has_root_principal(conn).await?;
    let yrn = if let Some(user_id) = current.user_id {
        crate::models::user_users::Entity::find_by_id(user_id)
            .one(conn)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?
            .yrn(current.tenant_id)
    } else {
        current.yrn()
    };
    Ok(AccessIdentity {
        current,
        yrn,
        workspace_name: workspace.and_then(|workspace| {
            crate::models::resource_tags::display_name(&workspace.resource_tags).map(str::to_owned)
        }),
        tenant_name: crate::models::resource_tags::display_name(&tenant.resource_tags)
            .map(str::to_owned),
        tenant_root,
        role_id: key.role_id,
    })
}

/// Serializes credential issuance with membership updates and checks attribution.
pub(crate) async fn require_key_attribution(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    user_id: Option<Uuid>,
) -> Result<(), YorishiroError> {
    crate::db::lock_tenant_membership(txn, tenant_id)
        .await
        .internal()?;
    crate::models::tenant_tenants::Model::require_active(txn, tenant_id).await?;
    if let Some(user_id) = user_id
        && !tenant_memberships::is_member(txn, tenant_id, user_id).await?
    {
        return Err(YorishiroError::Unauthenticated);
    }
    Ok(())
}
