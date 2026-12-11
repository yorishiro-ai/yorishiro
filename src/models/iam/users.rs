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
    display_name: Option<&str>,
) -> Result<user_users::Model, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::CreateUser, async |txn| {
        let user = crate::models::tenant_memberships::create_tenant_user_member(
            txn,
            actor.tenant_id,
            user_name,
            password,
            display_name,
        )
        .await?;
        crate::models::api_events::record(
            actor,
            Action::CreateUser,
            &serde_json::json!({"user_id": user.id}),
        )?;
        Ok(user)
    })
    .await
}

/// Applies tag changes, with the legacy display name field as an alias for `Name`.
pub(crate) async fn update_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Uuid,
    display_name: crate::dtos::common::NullableUpdate<String>,
    mut resource_tags: BTreeMap<String, Option<String>>,
) -> Result<user_users::Model, YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::UpdateUser, async |txn| {
        if let crate::dtos::common::NullableUpdate::Replace(name) = display_name
            && resource_tags
                .insert(crate::models::resource_tags::NAME.to_owned(), name)
                .is_some()
        {
            return Err(YorishiroError::ValidationFailed {
                message: "display_name and resource_tags.Name cannot both be set".into(),
                details: vec![],
                hint: "provide resource_tags.Name only".into(),
            });
        }
        if resource_tags.is_empty() {
            return user_users::find_in_tenant(txn, actor.tenant_id, user_id).await;
        }
        let user =
            user_users::update_resource_tags(txn, actor.tenant_id, user_id, resource_tags).await?;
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

/// Sets a user's password and revokes every key issued to them.
pub(crate) async fn update_login_profile_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
    user_id: Uuid,
    password: &str,
) -> Result<(), YorishiroError> {
    crate::models::iam::access::run_tenant(db, actor, Action::UpdateLoginProfile, async |txn| {
        if crate::models::iam_tenant_roots::Model::contains(txn, actor.tenant_id, user_id).await? {
            return Err(YorishiroError::Conflict {
                message: "tenant root password recovery requires the administrator CLI".into(),
            });
        }
        user_users::reset_tenant_password(txn, actor.tenant_id, user_id, password).await?;
        crate::models::api_events::record(
            actor,
            Action::UpdateLoginProfile,
            &serde_json::json!({"user_id": user_id}),
        )?;
        Ok(())
    })
    .await
}
