//! Explicit operations that compose more than one tenancy table.

use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait,
    PaginatorTrait, QueryFilter,
};
use uuid::Uuid;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::{tenant_memberships, workspace_workspaces};
use crate::models::access_keys::SessionSource;
use crate::models::iam::policy::Resource;

pub(crate) struct SetupAccount {
    pub(crate) user_id: Uuid,
    pub(crate) email: String,
    pub(crate) tenant_id: Uuid,
}

/// # Errors
/// Returns an error if the root is not a member or a root already exists.
pub async fn assign_initial_root(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<(), YorishiroError> {
    crate::models::iam_tenant_roots::Model::create(txn, tenant_id, user_id).await
}

/// Issues a login access key after rechecking the account and membership.
///
/// # Errors
/// Rejects missing, ambiguous or disabled memberships and changed credentials.
pub async fn issue_login_key(
    db: &sea_orm::DatabaseConnection,
    user_id: Uuid,
    expected_password_hash: Option<&str>,
    expected_tenant: Option<Uuid>,
) -> Result<(crate::models::access_keys::CreatedTenantAccessKey, Uuid), YorishiroError> {
    let (key, tenant, _) = issue_login_session(
        db,
        user_id,
        expected_password_hash,
        expected_tenant,
        None,
        expected_password_hash.map(|_| SessionSource::Password),
    )
    .await?;
    Ok((key, tenant))
}

pub(crate) async fn issue_login_session(
    db: &sea_orm::DatabaseConnection,
    user_id: Uuid,
    expected_password_hash: Option<&str>,
    expected_tenant: Option<Uuid>,
    requested_seconds: Option<u32>,
    source: Option<SessionSource>,
) -> Result<
    (
        crate::models::access_keys::CreatedTenantAccessKey,
        Uuid,
        u32,
    ),
    YorishiroError,
> {
    let txn = crate::db::begin_write(db).await.internal()?;
    let memberships = tenant_memberships::Entity::find()
        .filter(tenant_memberships::Column::UserId.eq(user_id))
        .all(&txn)
        .await
        .internal()?;
    let [membership] = memberships.as_slice() else {
        return Err(YorishiroError::AccessDenied {
            message: "this account must belong to exactly one tenant".into(),
            hint: "ask a tenant administrator to resolve the account membership".into(),
        });
    };
    let tenant_id = membership.tenant_id;
    if expected_tenant.is_some_and(|expected| expected != tenant_id) {
        return Err(YorishiroError::Unauthenticated);
    }
    crate::db::lock_tenant_membership(&txn, tenant_id)
        .await
        .internal()?;
    crate::db::lock_for_update(&txn, &format!("user-membership:{user_id}"))
        .await
        .internal()?;
    let current = tenant_memberships::Entity::find()
        .filter(tenant_memberships::Column::UserId.eq(user_id))
        .all(&txn)
        .await
        .internal()?;
    if current.len() != 1 || current[0].tenant_id != tenant_id {
        return Err(YorishiroError::Unauthenticated);
    }
    let user = crate::models::user_users::Entity::find_by_id(user_id)
        .one(&txn)
        .await
        .internal()?
        .ok_or(YorishiroError::Unauthenticated)?;
    if expected_password_hash.is_some_and(|hash| user.password_hash.as_deref() != Some(hash))
        || user.tenant_id.is_some_and(|id| id != tenant_id)
    {
        return Err(YorishiroError::Unauthenticated);
    }
    let is_root =
        crate::models::iam_tenant_roots::Model::contains(&txn, tenant_id, user_id).await?;
    let seconds = if is_root {
        crate::models::access_keys::ROOT_SESSION_SECONDS
    } else {
        let configured = user
            .session_seconds
            .map(u32::try_from)
            .transpose()
            .internal()?;
        let requested =
            crate::models::access_keys::session_seconds(requested_seconds.or(configured))?;
        configured.map_or(requested, |limit| requested.min(limit))
    };
    let expires_at =
        (crate::data::time::now() + chrono::Duration::seconds(i64::from(seconds))).fixed_offset();
    let key = crate::models::access_keys::Entity::create_login_key(
        &txn, tenant_id, user_id, expires_at, source,
    )
    .await?;
    txn.commit().await.internal()?;
    // The key is already issued, so a trail failure here is logged and the completed row carries the identity.
    if let Err(error) = crate::controllers::middleware::access_log::authenticated(
        &crate::models::access_keys::AuthContext {
            access_key_id: key.id,
            workspace_id: None,
            tenant_id,
            user_id: Some(user_id),
        },
    )
    .await
    {
        tracing::error!(%error, "the sign-in could not be attributed in the trail");
    }
    Ok((key, tenant_id, seconds))
}

/// # Errors
/// Returns an error if account creation or membership insertion fails.
pub async fn register_member(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    email: &str,
    password: &str,
    resource_tags: serde_json::Value,
) -> Result<crate::models::user_users::Model, YorishiroError> {
    let user = crate::models::user_users::create_user(txn, email, password, resource_tags).await?;
    crate::models::tenant_memberships::add_member_in_transaction(txn, tenant_id, user.id).await?;
    Ok(user)
}

pub(crate) async fn signup_account(
    db: &sea_orm::DatabaseConnection,
    max_tenants: Option<i32>,
    email: &str,
    password: &str,
    resource_tags: std::collections::BTreeMap<String, String>,
) -> Result<(crate::models::user_users::Model, Uuid), YorishiroError> {
    let tags = crate::models::resource_tags::from_map(
        resource_tags,
        crate::models::resource_tags::Keys::IgnoreCase,
    )?;
    let name = crate::models::resource_tags::display_name(&tags)
        .unwrap_or(email)
        .to_owned();
    let txn = crate::db::begin_write(db).await.internal()?;
    let tenant = crate::models::tenant_tenants::create_tenant(&txn, &name, max_tenants).await?;
    let user = register_member(&txn, tenant.id, email, password, tags).await?;
    assign_initial_root(&txn, tenant.id, user.id).await?;
    txn.commit().await.internal()?;
    Ok((user, tenant.id))
}

pub(crate) async fn setup_first_account(
    db: &sea_orm::DatabaseConnection,
    max_tenants: Option<i32>,
    email: &str,
    password: &str,
    resource_tags: std::collections::BTreeMap<String, String>,
) -> Result<SetupAccount, YorishiroError> {
    use crate::models::tenant_tenants;

    let tags = crate::models::resource_tags::from_map(
        resource_tags,
        crate::models::resource_tags::Keys::IgnoreCase,
    )?;
    if max_tenants.is_none() {
        return Err(YorishiroError::not_found(
            "the setup wizard is not enabled on this deployment",
        ));
    }
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::db::lock_for_update(&txn, "setup").await.internal()?;
    if tenant_tenants::count_tenants(&txn).await? > 0 {
        return Err(YorishiroError::Conflict {
            message: "this deployment has already been set up".into(),
        });
    }
    let tenant = tenant_tenants::create_tenant(&txn, "default", max_tenants).await?;
    let user = register_member(&txn, tenant.id, email, password, tags).await?;
    assign_initial_root(&txn, tenant.id, user.id).await?;
    txn.commit().await.internal()?;
    Ok(SetupAccount {
        user_id: user.id,
        email: user.root_email(),
        tenant_id: tenant.id,
    })
}

/// A login candidate carries optional display labels alongside the stable IDs.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct LoginWorkspace {
    pub workspace_id: Uuid,
    pub workspace_name: Option<String>,
    pub tenant_id: Uuid,
    pub tenant_name: Option<String>,
}

/// Discovers workspaces within the authenticated credential's tenant boundary.
///
/// # Errors
/// Rejects callers without `workspace:DiscoverWorkspaces` and propagates discovery failures.
pub(crate) async fn discover_workspaces(
    conn: &sea_orm::DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
) -> Result<Vec<LoginWorkspace>, YorishiroError> {
    use crate::models::iam::access::IamEvaluation;
    use crate::models::iam::policy::{Action, Resource};
    let txn = crate::db::begin_write(conn).await.internal()?;
    let evaluation = IamEvaluation::load(&txn, actor).await?;
    evaluation
        .require(
            Action::DiscoverWorkspaces,
            Resource::Tenant {
                tenant_id: actor.tenant_id,
            },
        )
        .await?;
    let workspaces = workspace_workspaces::Entity::find()
        .filter(workspace_workspaces::Column::TenantId.eq(actor.tenant_id))
        .find_also_related(crate::models::_entities::tenant_tenants::Entity)
        .all(&txn)
        .await
        .internal()?;
    let mut candidates = Vec::new();
    for (workspace, tenant) in workspaces {
        match evaluation
            .require(
                Action::GetWorkspace,
                Resource::Workspace {
                    tenant_id: actor.tenant_id,
                    workspace_id: workspace.id,
                },
            )
            .await
        {
            Ok(()) => {
                let tenant = tenant.ok_or(YorishiroError::Unauthenticated)?;
                candidates.push(LoginWorkspace {
                    workspace_id: workspace.id,
                    workspace_name: crate::models::resource_tags::display_name(
                        &workspace.resource_tags,
                    )
                    .map(str::to_owned),
                    tenant_id: tenant.id,
                    tenant_name: crate::models::resource_tags::display_name(&tenant.resource_tags)
                        .map(str::to_owned),
                });
            }
            Err(YorishiroError::AccessDenied { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    txn.commit().await.internal()?;
    Ok(candidates)
}

struct LoginMembership {
    tenant_id: Uuid,
    tenant_name: Option<String>,
}

/// Lists the workspaces a verified user may open, across the tenants they belong to.
pub async fn login_options(
    conn: &impl ConnectionTrait,
    user_id: Uuid,
) -> Result<Vec<LoginWorkspace>, YorishiroError> {
    use crate::models::_entities::tenant_tenants;
    let rows = tenant_memberships::Entity::find()
        .filter(tenant_memberships::Column::UserId.eq(user_id))
        .find_also_related(tenant_tenants::Entity)
        .all(conn)
        .await
        .internal()?;
    let mut memberships = Vec::with_capacity(rows.len());
    for (_, tenant) in rows {
        let tenant = tenant.or_internal("membership tenant missing")?;
        if tenant.disabled_at.is_some() {
            continue;
        }
        memberships.push(LoginMembership {
            tenant_id: tenant.id,
            tenant_name: crate::models::resource_tags::display_name(&tenant.resource_tags)
                .map(str::to_owned),
        });
    }
    memberships.sort_by_key(|membership| membership.tenant_id);
    let mut candidates = Vec::new();
    if !memberships.is_empty() {
        let workspaces = workspace_workspaces::Entity::find()
            .filter(
                workspace_workspaces::Column::TenantId
                    .is_in(memberships.iter().map(|membership| membership.tenant_id)),
            )
            .all(conn)
            .await
            .internal()?;
        let names: std::collections::BTreeMap<_, _> = memberships
            .iter()
            .map(|membership| (membership.tenant_id, &membership.tenant_name))
            .collect();
        let mut permissions = std::collections::BTreeMap::new();
        for membership in &memberships {
            let root = crate::models::iam_tenant_roots::Model::contains(
                conn,
                membership.tenant_id,
                user_id,
            )
            .await?;
            let mut policies = Vec::new();
            if !root {
                for record in crate::models::iam_policies::Model::effective_for_user(
                    conn,
                    membership.tenant_id,
                    user_id,
                )
                .await?
                {
                    policies.push(record.parse(membership.tenant_id)?);
                }
            }
            permissions.insert(membership.tenant_id, (root, policies));
        }
        for workspace in workspaces {
            let (root, policies) = &permissions[&workspace.tenant_id];
            if !root
                && !crate::models::iam::policy::Policy::allows(
                    policies,
                    workspace.tenant_id,
                    crate::models::iam::policy::Action::GetWorkspace,
                    Resource::Workspace {
                        tenant_id: workspace.tenant_id,
                        workspace_id: workspace.id,
                    },
                    |tenant, id| tenant == workspace.tenant_id && id == workspace.id,
                )
            {
                continue;
            }
            let tenant_name = names
                .get(&workspace.tenant_id)
                .or_internal("workspace membership missing")?;
            candidates.push(LoginWorkspace {
                workspace_id: workspace.id,
                workspace_name: crate::models::resource_tags::display_name(
                    &workspace.resource_tags,
                )
                .map(str::to_owned),
                tenant_id: workspace.tenant_id,
                tenant_name: (*tenant_name).clone(),
            });
        }
    }
    candidates.sort_by_key(|candidate| (candidate.tenant_id, candidate.workspace_id));
    Ok(candidates)
}

/// Creates a workspace under `tenant_id`, enforcing the tenant's `max_workspaces` cap (`None` means unlimited).
///
/// `conn` is a transaction because the tenant lock taken before counting is transaction-scoped, and a pool would release it before the insert.
/// Racing creates serialize on that lock; a racing delete only lowers the count.
///
/// # Errors
/// Returns an error if the tenant is missing, its workspace limit is reached, or a database operation fails.
pub async fn create_workspace(
    conn: &DatabaseTransaction,
    tenant_id: Uuid,
    display_name: &str,
    max_entities: Option<i32>,
) -> Result<workspace_workspaces::Model, YorishiroError> {
    use crate::models::resource_tags::{Keys, NAME, from_map};
    let tags = from_map(
        [(NAME.to_owned(), display_name.to_owned())].into(),
        Keys::Exact,
    )?;
    create_workspace_with_quota(conn, tenant_id, None, tags, max_entities, None).await
}

async fn create_workspace_with_quota(
    conn: &DatabaseTransaction,
    tenant_id: Uuid,
    name: Option<String>,
    resource_tags: serde_json::Value,
    max_entities: Option<i32>,
    workspace_quota: Option<i32>,
) -> Result<workspace_workspaces::Model, YorishiroError> {
    use crate::models::_entities::tenant_tenants;
    use crate::models::iam::names;
    use crate::models::workspace_workspaces::WorkspaceStatus;

    crate::db::lock_tenant_membership(conn, tenant_id)
        .await
        .internal()?;
    crate::models::tenant_tenants::Model::require_active(conn, tenant_id).await?;
    let tenant = tenant_tenants::Entity::find_by_id(tenant_id)
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("tenant '{tenant_id}' was not found"))?;

    if let Some(max) = crate::data::quotas::effective_limit(tenant.max_workspaces, workspace_quota)
    {
        let count = workspace_workspaces::Entity::find()
            .filter(workspace_workspaces::Column::TenantId.eq(tenant_id))
            .count(conn)
            .await
            .internal()?;
        if count >= u64::from(max.max(0).cast_unsigned()) {
            return Err(YorishiroError::Conflict {
                message: format!(
                    "tenant '{tenant_id}' has reached its workspace limit ({max}); \
                     raise max_workspaces or delete an existing workspace"
                ),
            });
        }
    }

    let id = crate::db::new_id();
    let name = name.unwrap_or_else(|| format!("workspace-{}", id.simple()));
    names::validate_name("workspace", &name, names::MAX_WORKSPACE_NAME_CHARS)?;
    let active = workspace_workspaces::ActiveModel {
        id: ActiveValue::Set(id),
        tenant_id: ActiveValue::Set(tenant_id),
        name_key: ActiveValue::Set(names::name_key(&name)),
        name: ActiveValue::Set(name),
        resource_tags: ActiveValue::Set(resource_tags),
        max_entities: ActiveValue::Set(max_entities),
        status: ActiveValue::Set(WorkspaceStatus::SchemaPending.as_db_str().to_owned()),
        ..Default::default()
    };

    active.insert(conn).await.map_err(|error| {
        YorishiroError::conflict_on_unique(error, "a workspace with this name already exists")
    })
}

pub(crate) async fn create_workspace_in_context(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    mut input: crate::dtos::workspaces::CreateWorkspaceRequest,
) -> Result<workspace_workspaces::Model, YorishiroError> {
    input.fold_legacy();
    let tags = crate::models::resource_tags::from_map(
        input.resource_tags,
        crate::models::resource_tags::Keys::Exact,
    )?;
    if input.max_entities.is_some_and(|limit| limit < 0) {
        return Err(YorishiroError::Conflict {
            message: "max_entities must not be negative".into(),
        });
    }
    // The plan caps may open their own connection, so resolve them before this transaction holds one.
    let quota = crate::data::quotas::for_tenant(ctx, actor.tenant_id).await?;
    let txn = crate::db::begin_write(&ctx.db).await.internal()?;
    crate::models::iam::access::require_iam_action(
        &txn,
        actor,
        crate::models::iam::policy::Action::CreateWorkspace,
        Resource::Tenant {
            tenant_id: actor.tenant_id,
        },
    )
    .await?;
    let workspace = create_workspace_with_quota(
        &txn,
        actor.tenant_id,
        input.name,
        tags,
        input.max_entities,
        quota.workspaces,
    )
    .await?;
    crate::models::api_events::record(
        actor,
        crate::models::iam::policy::Action::CreateWorkspace,
        &serde_json::json!({"target": Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id: workspace.id,
        }.yrn()}),
    )?;
    txn.commit().await.internal()?;
    Ok(workspace)
}

/// # Errors
/// Rejects revoked credentials, missing permission, foreign targets or the last workspace.
pub async fn delete_workspace_as(
    db: &sea_orm::DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::models::workspace_workspaces::get_workspace_in_tenant(
        &txn,
        actor.tenant_id,
        workspace_id,
    )
    .await?;
    crate::models::iam::access::require_iam_action(
        &txn,
        actor,
        crate::models::iam::policy::Action::DeleteWorkspace,
        Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        },
    )
    .await?;
    crate::models::workspace_workspaces::delete_workspace(&txn, actor.tenant_id, workspace_id)
        .await?;
    crate::models::api_events::record(
        actor,
        crate::models::iam::policy::Action::DeleteWorkspace,
        &serde_json::json!({"target": Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        }.yrn()}),
    )?;
    txn.commit().await.internal()?;
    Ok(())
}
