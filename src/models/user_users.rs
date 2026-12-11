pub use crate::models::_entities::user_users::{ActiveModel, Entity, Model};
use sea_orm::entity::prelude::*;

mod operations;

pub use operations::DeletionOutcome;
pub use operations::create_user;
pub use operations::delete_by_operator;
pub use operations::reset_root_password_by_operator;
pub(crate) use operations::{create_tenant_user, reset_tenant_password};
pub(crate) use operations::{find_in_tenant, update_resource_tags};
pub(crate) use operations::{verify_login, verify_tenant_login};

impl Model {
    pub(crate) fn display_name(&self) -> Option<&str> {
        self.resource_tags
            .get(NAME_TAG)
            .and_then(serde_json::Value::as_str)
    }

    /// The YRN of the user in `tenant_id`; a root user has no name and uses the tenant's root YRN.
    pub(crate) fn yrn(&self, tenant_id: Uuid) -> String {
        self.user_name.as_deref().map_or_else(
            || crate::models::iam::names::root_yrn(tenant_id),
            |name| crate::models::iam::names::user_yrn(tenant_id, name),
        )
    }

    /// The email of a root user, which every root user has.
    pub(crate) fn root_email(&self) -> String {
        self.email.clone().unwrap_or_default()
    }
}

pub(crate) const NAME_TAG: &str = "Name";

pub(crate) fn tags_from_display_name(name: Option<&str>) -> serde_json::Value {
    name.map_or_else(
        || serde_json::json!({}),
        |name| serde_json::json!({NAME_TAG: name}),
    )
}

crate::models::stamped::stamped_behavior!(id, created);
