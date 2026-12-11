//! IAM group model: creating, updating tags, reading and deleting groups.
//! A group name is unique within its tenant regardless of case.

use std::collections::BTreeMap;

use sea_orm::{ActiveValue::Set, QueryFilter, QueryOrder, QuerySelect, entity::prelude::*};

use crate::error::{OptionExt, ResultExt, YorishiroError};
pub use crate::models::_entities::iam_groups::{ActiveModel, Column, Entity, Model};
use crate::models::iam::names;
use crate::models::iam::policy::Action;

crate::models::stamped::stamped_behavior!(id, created, updated);

/// A group with the users that belong to it.
#[derive(Debug)]
pub struct GroupView {
    pub group: Model,
    pub members: Vec<crate::models::user_users::Model>,
}

impl Model {
    #[must_use]
    pub fn yrn(&self) -> String {
        names::group_yrn(self.tenant_id, &self.name)
    }

    pub(crate) async fn list_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        params: crate::models::pagination::ListParams,
    ) -> Result<Vec<Self>, YorishiroError> {
        crate::models::iam::access::run_tenant(db, actor, Action::ListGroups, async |txn| {
            let rows = Entity::find()
                .filter(Column::TenantId.eq(actor.tenant_id))
                .order_by_asc(Column::NameKey)
                .order_by_asc(Column::Id)
                .limit(params.limit())
                .offset(params.offset())
                .all(txn)
                .await
                .internal()?;
            Ok(rows)
        })
        .await
    }

    pub(crate) async fn get_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        id: Uuid,
    ) -> Result<GroupView, YorishiroError> {
        crate::models::iam::access::run_tenant(db, actor, Action::GetGroup, async |txn| {
            let group = Self::find(txn, actor.tenant_id, id)
                .await?
                .or_not_found("IAM group was not found")?;
            let members =
                crate::models::iam_group_memberships::Model::members(txn, actor.tenant_id, id)
                    .await?;
            Ok(GroupView { group, members })
        })
        .await
    }

    pub(crate) async fn delete_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        id: Uuid,
    ) -> Result<(), YorishiroError> {
        crate::models::iam::access::run_tenant(db, actor, Action::DeleteGroup, async |txn| {
            Self::find(txn, actor.tenant_id, id)
                .await?
                .or_not_found("IAM group was not found")?;
            crate::db::lock_tenant_membership(txn, actor.tenant_id)
                .await
                .internal()?;
            let members =
                crate::models::iam_group_memberships::Model::count(txn, actor.tenant_id, id).await?;
            let policies =
                crate::models::iam_group_policy_attachments::Model::count(txn, actor.tenant_id, id)
                    .await?;
            if members > 0 || policies > 0 {
                return Err(YorishiroError::Conflict {
                    message: format!(
                        "the group still has {members} member(s) and {policies} attached policy(ies); remove them first"
                    ),
                });
            }
            Self::delete(txn, actor.tenant_id, id).await?;
            crate::models::api_events::record(
                actor,
                Action::DeleteGroup,
                &serde_json::json!({"group_id": id}),
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn update_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        id: Uuid,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<Self, YorishiroError> {
        // UpdateGroup takes the tenant's write lock before the tag map is read.
        crate::models::iam::access::run_tenant(db, actor, Action::UpdateGroup, async |txn| {
            let mut group = Self::find(txn, actor.tenant_id, id)
                .await?
                .or_not_found("IAM group was not found")?;
            if changes.is_empty() {
                return Ok(group);
            }
            crate::models::resource_tags::apply_changes(
                &mut group.resource_tags,
                changes,
                crate::models::resource_tags::Keys::Exact,
            )?;
            let tags = std::mem::take(&mut group.resource_tags);
            let mut group: ActiveModel = group.into();
            group.resource_tags = Set(tags);
            let group = group.update(txn).await.internal()?;
            crate::models::api_events::record(
                actor,
                Action::UpdateGroup,
                &serde_json::json!({"group_id": id}),
            )?;
            Ok(group)
        })
        .await
    }

    pub(crate) async fn create_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        name: String,
    ) -> Result<Self, YorishiroError> {
        crate::models::iam::access::run_tenant(db, actor, Action::CreateGroup, async |txn| {
            names::validate_name("group", &name, names::MAX_GROUP_NAME_CHARS)?;
            let group = Self::create(txn, actor.tenant_id, name).await?;
            crate::models::api_events::record(
                actor,
                Action::CreateGroup,
                &serde_json::json!({"group_id": group.id}),
            )?;
            Ok(group)
        })
        .await
    }

    pub(crate) async fn create(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        name: String,
    ) -> Result<Self, YorishiroError> {
        ActiveModel {
            tenant_id: Set(tenant_id),
            name_key: Set(names::name_key(&name)),
            name: Set(name),
            ..Default::default()
        }
        .insert(txn)
        .await
        .map_err(|error| {
            YorishiroError::conflict_on_unique(error, "an IAM group with this name already exists")
        })
    }

    pub(crate) async fn find(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        id: Uuid,
    ) -> Result<Option<Self>, YorishiroError> {
        Entity::find_by_id(id)
            .filter(Column::TenantId.eq(tenant_id))
            .one(txn)
            .await
            .internal()
    }

    pub(crate) async fn delete(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        id: Uuid,
    ) -> Result<bool, YorishiroError> {
        crate::db::lock_tenant_membership(txn, tenant_id)
            .await
            .internal()?;
        Ok(Entity::delete_many()
            .filter(Column::TenantId.eq(tenant_id))
            .filter(Column::Id.eq(id))
            .exec(txn)
            .await
            .internal()?
            .rows_affected
            != 0)
    }
}
