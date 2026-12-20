use std::sync::Arc;

use loco_rs::app::AppContext;

use crate::error::{OptionExt, YorishiroError};

pub(crate) const DEFAULT_TENANT_CAP: i32 = 1;

/// A configured deployment quota, or a backend isolation constraint that cannot be relaxed.
pub(crate) enum TenantLimit {
    Unlimited,
    Configured(i32),
    SingleTenant,
}

impl TenantLimit {
    pub(crate) fn resolve(backend: sea_orm::DatabaseBackend, configured: Option<i32>) -> Self {
        match backend {
            sea_orm::DatabaseBackend::Sqlite => Self::SingleTenant,
            _ => configured.map_or(Self::Unlimited, Self::Configured),
        }
    }

    pub(crate) fn maximum(&self) -> Option<u64> {
        match self {
            Self::Unlimited => None,
            Self::Configured(max) => Some(u64::from((*max).max(0).cast_unsigned())),
            Self::SingleTenant => Some(1),
        }
    }

    pub(crate) fn exhausted(&self) -> YorishiroError {
        let remedy = match self {
            Self::SingleTenant => {
                "this backend has no database-enforced tenant isolation; use PostgreSQL for more than one tenant"
            }
            _ => "raise YORISHIRO_MAX_TENANTS or delete an existing tenant",
        };
        YorishiroError::Conflict {
            message: format!(
                "this deployment has reached its tenant limit ({}); {remedy}",
                self.maximum().unwrap_or_default()
            ),
        }
    }
}

/// Resolves the edition's tenant cap at use time so licence expiry takes effect.
#[derive(Clone)]
pub(crate) struct TenantCap(Arc<dyn Fn() -> Option<i32> + Send + Sync>);

impl TenantCap {
    pub(crate) fn new(resolve: impl Fn() -> Option<i32> + Send + Sync + 'static) -> Self {
        Self(Arc::new(resolve))
    }

    pub(crate) fn resolve(ctx: &AppContext) -> Result<Option<i32>, YorishiroError> {
        let cap = ctx
            .shared_store
            .get::<Self>()
            .or_internal("tenant cap policy missing")?;
        Ok((cap.0)())
    }
}

/// The cap of a deployment without an edition tenant policy: one tenant.
///
/// The warning is deferred to the first resolve so an edition that installs its own cap, and so
/// never calls this closure, does not report the configured value as ignored.
pub(crate) fn default_cap(configured: i32) -> impl Fn() -> Option<i32> + Send + Sync + 'static {
    let warned = std::sync::atomic::AtomicBool::new(false);
    move || {
        if configured != DEFAULT_TENANT_CAP
            && !warned.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                "YORISHIRO_MAX_TENANTS is ignored in Community Edition; enforcing one tenant"
            );
        }
        Some(DEFAULT_TENANT_CAP)
    }
}
