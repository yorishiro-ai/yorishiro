//! Tenant model: detail and metadata updates, the infrastructure tenant, and the creation and retirement operations in its submodules.

use crate::error::OptionExt;
pub use crate::models::_entities::tenant_tenants::{ActiveModel, Entity, Model};
use sea_orm::entity::prelude::*;

mod operations;
pub mod retirement;

pub(crate) use operations::count_tenants;
pub use operations::create_tenant;

/// # Errors
/// Rejects unauthorized credentials or propagates database errors.
pub(crate) async fn detail_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
) -> Result<Model, crate::error::YorishiroError> {
    use crate::error::ResultExt;
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::GetTenant,
    )
    .await?;
    let tenant = Model::find_by_id(&txn, actor.tenant_id).await?;
    txn.commit().await.internal()?;
    Ok(tenant)
}

/// Updates the current tenant's name, resource tags and manual workspace cap.
///
/// # Errors
/// Rejects unauthorized credentials, invalid names or caps and propagates persistence errors.
pub(crate) async fn update_as(
    db: &DatabaseConnection,
    actor: &crate::models::access_keys::AuthContext,
    input: crate::dtos::tenants::UpdateTenantRequest,
) -> Result<Model, crate::error::YorishiroError> {
    use crate::error::{ResultExt, YorishiroError};
    let txn = crate::models::iam::access::begin_tenant(
        db,
        actor,
        crate::models::iam::policy::Action::UpdateTenant,
    )
    .await?;
    if matches!(input.max_workspaces, crate::dtos::common::NullableUpdate::Replace(Some(limit)) if limit < 0)
    {
        return Err(YorishiroError::Conflict {
            message: "max_workspaces must be non-negative".into(),
        });
    }
    let mut tenant = Model::find_by_id(&txn, actor.tenant_id).await?;
    let tags = if input.resource_tags.is_empty() {
        None
    } else {
        crate::models::resource_tags::apply_changes(
            &mut tenant.resource_tags,
            input.resource_tags,
            crate::models::resource_tags::Keys::Exact,
        )?;
        Some(std::mem::take(&mut tenant.resource_tags))
    };
    let mut active: ActiveModel = tenant.into();
    if let Some(tags) = tags {
        active.resource_tags = sea_orm::ActiveValue::Set(tags);
    }
    if let Some(name) = input.name {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            return Err(YorishiroError::Conflict {
                message: "name must be between 1 and 100 characters".into(),
            });
        }
        active.name = sea_orm::ActiveValue::Set(name.to_owned());
    }
    if let crate::dtos::common::NullableUpdate::Replace(cap) = input.max_workspaces {
        active.max_workspaces = sea_orm::ActiveValue::Set(cap);
    }
    let updated = active
        .update(&txn)
        .await
        .map_err(|error| YorishiroError::not_found_on_missing(error, "tenant was not found"))?;
    crate::models::api_events::record(
        actor,
        crate::models::iam::policy::Action::UpdateTenant,
        &serde_json::json!({"target": crate::models::iam::policy::Resource::Tenant {
            tenant_id: actor.tenant_id,
        }.yrn()}),
    )?;
    txn.commit().await.internal()?;
    Ok(updated)
}

/// The nil UUID reserved for infrastructure tenants that own no members and no data of their own.
pub(crate) const INFRASTRUCTURE_TENANT_ID: Uuid = Uuid::nil();

crate::models::stamped::stamped_behavior!(id, created);

impl Model {
    /// Rejects credentials and new grants for a disabled or missing tenant.
    ///
    /// # Errors
    /// Returns unauthenticated for unavailable tenants or propagates database failures.
    pub(crate) async fn require_active(
        conn: &impl ConnectionTrait,
        id: Uuid,
    ) -> Result<(), crate::error::YorishiroError> {
        use crate::error::{ResultExt, YorishiroError};
        Entity::find_by_id(id)
            .one(conn)
            .await
            .internal()?
            .filter(|tenant| tenant.disabled_at.is_none())
            .ok_or(YorishiroError::Unauthenticated)?;
        Ok(())
    }

    /// Fetches a tenant by its primary key.
    pub async fn find_by_id(
        conn: &impl ConnectionTrait,
        id: Uuid,
    ) -> Result<Self, crate::error::YorishiroError> {
        use crate::error::ResultExt;

        Entity::find_by_id(id)
            .one(conn)
            .await
            .internal()?
            .or_not_found("tenant not found")
    }
}
