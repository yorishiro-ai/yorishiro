//! Operation-time quota limits supplied by the active edition, and how they combine with operator-set limits.

use std::sync::Arc;

use loco_rs::app::AppContext;
use loco_rs::prelude::async_trait;
use uuid::Uuid;

use crate::YorishiroError;

#[derive(Clone, Copy, Default)]
pub(crate) struct Quotas {
    pub(crate) workspaces: Option<i32>,
    pub(crate) entities: Option<i32>,
}

/// Supplies the plan-based limits of one tenant.
///
/// An edition installs its own in `shared_store`; [`OperatorQuotas`] is the default of a deployment without one.
#[async_trait]
pub(crate) trait QuotaPolicy: Send + Sync {
    async fn quotas(&self, ctx: &AppContext, tenant_id: Uuid) -> Result<Quotas, YorishiroError>;
}

/// The policy of a deployment without plan-based quotas: operator-set limits only.
pub(crate) struct OperatorQuotas;

#[async_trait]
impl QuotaPolicy for OperatorQuotas {
    async fn quotas(&self, _ctx: &AppContext, _tenant_id: Uuid) -> Result<Quotas, YorishiroError> {
        Ok(Quotas::default())
    }
}

/// The policy a deployment gets when it does not choose one.
#[must_use]
pub(crate) fn default_policy() -> Arc<dyn QuotaPolicy> {
    Arc::new(OperatorQuotas)
}

pub(crate) async fn for_tenant(
    ctx: &AppContext,
    tenant_id: Uuid,
) -> Result<Quotas, YorishiroError> {
    let Some(policy) = ctx.shared_store.get::<Arc<dyn QuotaPolicy>>() else {
        return Err(YorishiroError::Internal(
            "quota policy unavailable: no policy is installed".into(),
        ));
    };
    policy.quotas(ctx, tenant_id).await
}

pub(crate) fn effective_limit(manual: Option<i32>, policy: Option<i32>) -> Option<i32> {
    match (manual, policy) {
        (Some(manual), Some(policy)) => Some(manual.min(policy)),
        (manual, policy) => manual.or(policy),
    }
}
