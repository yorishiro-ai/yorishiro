//! User operations that span the user, membership, group, policy and access key tables.

use std::collections::BTreeMap;

use uuid::Uuid;

use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;
use crate::models::iam::policy::Action;
use crate::models::user_users;

pub(crate) async fn list_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<user_users::Model>, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::ListUsers, async |txn| {
        let users =
            crate::models::tenant_memberships::list_member_users(txn, actor.tenant_id, page)
                .await?;
        Ok(users)
    })
    .await
}

pub(crate) async fn get_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Uuid,
) -> Result<user_users::Model, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::GetUser, async |txn| {
        let user = user_users::find_in_tenant(txn, actor.tenant_id, user_id).await?;
        Ok(user)
    })
    .await
}

/// Creates a user bound to the caller's tenant, signed in with tenant id, user name and password.
pub(crate) async fn create_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_name: &str,
    password: &str,
    resource_tags: BTreeMap<String, String>,
    session_seconds: Option<i32>,
) -> Result<user_users::Model, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::CreateUser, async |txn| {
        let user = crate::models::tenant_memberships::create_tenant_user_member(
            txn,
            actor.tenant_id,
            user_name,
            password,
            crate::models::resource_tags::from_map(
                resource_tags,
                crate::models::resource_tags::Keys::IgnoreCase,
            )?,
        )
        .await?;
        let user = if session_seconds.is_some() {
            user_users::update_user(
                txn,
                actor.tenant_id,
                user.id,
                BTreeMap::new(),
                session_seconds,
            )
            .await?
        } else {
            user
        };
        crate::models::api_events::record(
            actor,
            Action::CreateUser,
            &serde_json::json!({"user_id": user.id}),
        )?;
        Ok(user)
    })
    .await
}

/// Applies partial changes to a user's tags and password sign-in lifetime.
pub(crate) async fn update_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Uuid,
    resource_tags: BTreeMap<String, Option<String>>,
    session_seconds: Option<i32>,
) -> Result<user_users::Model, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::UpdateUser, async |txn| {
        if resource_tags.is_empty() && session_seconds.is_none() {
            return user_users::find_in_tenant(txn, actor.tenant_id, user_id).await;
        }
        if actor.user_id != Some(user_id)
            && crate::models::iam_tenant_roots::Model::contains(txn, actor.tenant_id, user_id)
                .await?
        {
            return Err(YorishiroError::AccessDenied {
                message: "only the tenant root can update the root user".into(),
                hint: "sign in as the tenant root".into(),
            });
        }
        let user = user_users::update_user(
            txn,
            actor.tenant_id,
            user_id,
            resource_tags,
            session_seconds,
        )
        .await?;
        crate::models::api_events::record(
            actor,
            Action::UpdateUser,
            &serde_json::json!({"user_id": user_id}),
        )?;
        Ok(user)
    })
    .await
}

/// Deletes a user, removes their IAM associations and revokes their access keys.
pub(crate) async fn delete_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Uuid,
) -> Result<(), YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::DeleteUser, async |txn| {
        user_users::find_in_tenant(txn, actor.tenant_id, user_id).await?;
        crate::models::tenant_memberships::remove_member_in_transaction(
            txn,
            actor.tenant_id,
            user_id,
        )
        .await?;
        crate::models::api_events::record(
            actor,
            Action::DeleteUser,
            &serde_json::json!({"user_id": user_id}),
        )?;
        Ok(())
    })
    .await
}

/// Sets a user's password.
/// The tenant root's password is changed only by the root, who proves the current one.
pub(crate) async fn update_login_profile_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Uuid,
    password: &str,
    current_password: Option<&str>,
) -> Result<(), YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::UpdateLoginProfile, async |txn| {
        if crate::models::iam_tenant_roots::Model::contains(txn, actor.tenant_id, user_id).await? {
            if actor.user_id != Some(user_id) {
                return Err(YorishiroError::AccessDenied {
                    message: "only the tenant root can change the root password".into(),
                    hint: "sign in as the tenant root".into(),
                });
            }
            user_users::change_root_password(txn, user_id, current_password, password).await?;
        } else {
            user_users::reset_tenant_password(txn, actor.tenant_id, user_id, password).await?;
        }
        crate::models::api_events::record(
            actor,
            Action::UpdateLoginProfile,
            &serde_json::json!({"user_id": user_id}),
        )?;
        Ok(())
    })
    .await
}
