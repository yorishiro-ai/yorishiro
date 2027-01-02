pub use crate::models::_entities::tenant_identity_providers::{ActiveModel, Entity, Model};

use std::fmt;

impl fmt::Debug for Model {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TenantIdentityProvider")
            .field("tenant_id", &self.tenant_id)
            .field("issuer_url", &self.issuer_url)
            .field("client_id", &self.client_id)
            .field("username_claim", &self.username_claim)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

crate::models::stamped::stamped_behavior!(created, updated);
