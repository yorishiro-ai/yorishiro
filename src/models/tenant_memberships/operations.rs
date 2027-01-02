//! Tenant membership operations: adding and removing members, creating tenant-bound users and listing them.

use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{tenant_memberships::Column, user_users};

use super::{ActiveModel, Entity};

pub(crate) async fn protect_root(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<(), YorishiroError> {
    if crate::models::iam_tenant_roots::Model::contains(txn, tenant_id, user_id).await? {
        return Err(YorishiroError::Conflict {
            message: "the tenant root cannot be changed or removed".into(),
        });
    }
    Ok(())
}

pub(crate) async fn add_member_in_transaction(
    conn: &DatabaseTransaction,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<(), YorishiroError> {
    crate::db::lock_tenant_membership(conn, tenant_id)
        .await
        .internal()?;
    crate::db::lock_for_update(conn, &format!("user-membership:{user_id}"))
        .await
        .internal()?;
    let active = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        user_id: ActiveValue::Set(user_id),
        ..Default::default()
    };
    active.insert(conn).await.map_err(|error| {
        YorishiroError::conflict_on_unique(
            error,
            "an account cannot belong to more than one tenant",
        )
    })?;
    Ok(())
}

/// Creates a tenant-bound user and its membership in the caller's transaction.
pub async fn create_tenant_user_member(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    user_name: &str,
    password: &str,
    resource_tags: serde_json::Value,
) -> Result<user_users::Model, YorishiroError> {
    let user = crate::models::user_users::create_tenant_user(
        txn,
        tenant_id,
        user_name,
        password,
        resource_tags,
    )
    .await?;
    add_member_in_transaction(txn, tenant_id, user.id).await?;
    Ok(user)
}

pub(crate) async fn remove_member_in_transaction(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::access_keys;
    protect_root(txn, tenant_id, user_id).await?;
    Entity::delete_many()
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::UserId.eq(user_id))
        .exec(txn)
        .await
        .internal()?;
    access_keys::Entity::revoke_matching(
        txn,
        sea_orm::Condition::all()
            .add(access_keys::Column::TenantId.eq(tenant_id))
            .add(access_keys::Column::UserId.eq(user_id)),
    )
    .await?;
    // A tenant-bound user has no life outside its tenant: removing the membership removes the account.
    user_users::Entity::delete_many()
        .filter(user_users::Column::Id.eq(user_id))
        .filter(user_users::Column::TenantId.eq(tenant_id))
        .exec(txn)
        .await
        .internal()?;
    Ok(())
}

/// Lists the users of a tenant, excluding its root, one page at a time.
pub(crate) async fn list_member_users(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<user_users::Model>, YorishiroError> {
    let mut query = Entity::find().filter(Column::TenantId.eq(tenant_id));
    if let Some(root) = crate::models::iam_tenant_roots::Entity::find_by_id(tenant_id)
        .one(conn)
        .await
        .internal()?
    {
        query = query.filter(Column::UserId.ne(root.user_id));
    }
    let memberships = query
        .find_also_related(user_users::Entity)
        .order_by_asc(Column::CreatedAt)
        .order_by_asc(Column::Id)
        .limit(page.limit())
        .offset(page.offset())
        .all(conn)
        .await
        .internal()?;
    Ok(memberships
        .into_iter()
        .filter_map(|(_, user)| user)
        .collect())
}

pub(crate) async fn is_member(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<bool, YorishiroError> {
    Ok(Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::UserId.eq(user_id))
        .one(conn)
        .await
        .internal()?
        .is_some())
}
