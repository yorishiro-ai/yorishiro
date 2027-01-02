//! Billing state stored in this crate's own `tenant_billing` table.
//!
//! The plan and the Stripe customer id live here, keyed by tenant id, because `models::tenant_tenants` knows nothing about billing.
//! A tenant with no row is unbilled, so reads return an `Option` rather than an error.

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::tenant_billing::{ActiveModel, Column, Entity};
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

/// A tenant's billing state.
/// Absent for any tenant that has never been through checkout.
#[derive(Clone)]
pub struct TenantBillingRecord {
    pub(crate) tenant_id: Uuid,
    pub plan: Option<String>,
    pub stripe_customer_id: Option<String>,
}

impl From<crate::models::_entities::tenant_billing::Model> for TenantBillingRecord {
    fn from(model: crate::models::_entities::tenant_billing::Model) -> Self {
        Self {
            tenant_id: model.tenant_id,
            plan: model.plan,
            stripe_customer_id: model.stripe_customer_id,
        }
    }
}

/// `None` means the tenant is unbilled, not that it is missing.
pub async fn get_billing(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
) -> Result<Option<TenantBillingRecord>, YorishiroError> {
    Entity::find()
        .filter(Column::TenantId.eq(tenant_id))
        .one(conn)
        .await
        .internal()
        .map(|row| row.map(TenantBillingRecord::from))
}

/// Resolves the tenant a Stripe webhook is about, since subscription events carry only the customer id.
pub(crate) async fn get_by_stripe_customer(
    conn: &impl ConnectionTrait,
    stripe_customer_id: &str,
) -> Result<Option<TenantBillingRecord>, YorishiroError> {
    Entity::find()
        .filter(Column::StripeCustomerId.eq(stripe_customer_id))
        .one(conn)
        .await
        .internal()
        .map(|row| row.map(TenantBillingRecord::from))
}

/// Records the Stripe customer id created for a tenant at checkout.
///
/// Upserts, because a resubscribe reaches checkout with an existing row.
/// A tenant on a paid plan keeps its customer, so a checkout naming another tenant's id cannot take over its billing.
/// The refusal is an error, so Stripe retries: a replacement checkout can arrive before the old subscription's cancellation.
pub async fn link_stripe_customer(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    stripe_customer_id: &str,
) -> Result<(), YorishiroError> {
    let paid_elsewhere = get_billing(conn, tenant_id).await?.is_some_and(|billing| {
        billing
            .stripe_customer_id
            .is_some_and(|linked| linked != stripe_customer_id)
            && billing
                .plan
                .is_some_and(|plan| plan != crate::edition::ee::data::plan::Plan::Free.as_str())
    });
    if paid_elsewhere {
        tracing::warn!(
            %tenant_id,
            "refusing a Stripe customer that differs from the one paying for this tenant's plan"
        );
        return Err(YorishiroError::BackendUnavailable {
            message: "this tenant's plan is paid by another customer; retry after it ends".into(),
        });
    }
    let active = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        stripe_customer_id: ActiveValue::Set(Some(stripe_customer_id.to_string())),
        updated_at: ActiveValue::Set(crate::data::time::now().into()),
        ..Default::default()
    };
    // `Entity::insert(..).on_conflict(..)` skips `before_save`, so the hook runs by hand to stamp timestamps.
    super::stamped::upsert(
        conn,
        active,
        [Column::TenantId],
        [Column::StripeCustomerId, Column::UpdatedAt],
    )
    .await?;
    Ok(())
}

/// Upserts because the plan can land before or after the customer id is linked.
/// The workspace cap lives on `tenant_tenants.max_workspaces`, so the caller applies it separately.
pub async fn set_plan(
    conn: &impl ConnectionTrait,
    tenant_id: Uuid,
    plan: &str,
) -> Result<(), YorishiroError> {
    let active = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        plan: ActiveValue::Set(Some(plan.to_string())),
        updated_at: ActiveValue::Set(crate::data::time::now().into()),
        ..Default::default()
    };
    super::stamped::upsert(
        conn,
        active,
        [Column::TenantId],
        [Column::Plan, Column::UpdatedAt],
    )
    .await?;
    Ok(())
}
