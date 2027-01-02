use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
            _ => {
                "delete an existing tenant, or raise YORISHIRO_MAX_TENANTS on a build with an active licence"
            }
        };
        YorishiroError::Conflict {
            message: format!(
                "this deployment has reached its tenant limit ({}); {remedy}",
                self.maximum().unwrap_or_default()
            ),
        }
    }
}

/// The edition's tenant cap, resolved at use time so licence expiry takes effect.
pub(crate) trait TenantPolicy: Send + Sync {
    /// The most tenants the deployment may hold, or `None` for no limit.
    fn cap(&self) -> Option<i32>;
}

/// The installed [`TenantPolicy`]'s cap, narrowed by what the database backend can isolate.
pub(crate) fn cap(ctx: &AppContext) -> Result<Option<i32>, YorishiroError> {
    let policy = ctx
        .shared_store
        .get::<Arc<dyn TenantPolicy>>()
        .or_internal("tenant cap policy missing")?;
    Ok(
        TenantLimit::resolve(ctx.db.get_database_backend(), policy.cap())
            .maximum()
            .map(|max| i32::try_from(max).unwrap_or(i32::MAX)),
    )
}

/// The cap of a deployment without an edition tenant policy: one tenant.
///
/// The warning is deferred to the first resolve so an edition that installs its own policy, and so never asks this one, does not report the configured value as ignored.
pub(crate) struct SingleTenantPolicy {
    configured: i32,
    warned: AtomicBool,
}

impl SingleTenantPolicy {
    pub(crate) const fn new(configured: i32) -> Self {
        Self {
            configured,
            warned: AtomicBool::new(false),
        }
    }
}

impl TenantPolicy for SingleTenantPolicy {
    fn cap(&self) -> Option<i32> {
        if self.configured != DEFAULT_TENANT_CAP && !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "YORISHIRO_MAX_TENANTS is ignored in Community Edition; enforcing one tenant"
            );
        }
        Some(DEFAULT_TENANT_CAP)
    }
}
