pub use crate::models::_entities::user_users::{ActiveModel, Entity, Model};
use sea_orm::entity::prelude::*;

use crate::error::YorishiroError;

mod operations;

pub use operations::create_user;
pub use operations::delete_by_operator;
pub use operations::reset_root_password_by_operator;
pub(crate) use operations::{change_root_password, create_tenant_user, reset_tenant_password};
pub(crate) use operations::{find_in_tenant, update_user};
pub(crate) use operations::{verify_login, verify_tenant_login};

impl Model {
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

pub(crate) fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

pub(crate) fn validate_email(email: &str) -> Result<(), YorishiroError> {
    let well_formed = email.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    }) && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    if !well_formed {
        return Err(YorishiroError::invalid_input(
            "email is not a valid address",
            "use an address like name@example.com",
        ));
    }
    Ok(())
}

crate::models::stamped::stamped_behavior!(id, created);
