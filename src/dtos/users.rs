//! Request and response types for users.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize, JsonSchema)]
pub(crate) struct UserRecord {
    pub(crate) user_id: Uuid,
    /// `yrn:iam:<tenant-id>:user/<name>`, or `yrn:iam:<tenant-id>:root` for the tenant root.
    pub(crate) yrn: String,
    pub(crate) tenant_id: Uuid,
    pub(crate) email: Option<String>,
    pub(crate) user_name: Option<String>,
    /// Administrator-set password sign-in lifetime in seconds. Null uses the default of 12 hours, or 1 hour for the root user.
    pub(crate) session_seconds: Option<i32>,
    #[schemars(with = "BTreeMap<String, String>")]
    pub(crate) resource_tags: serde_json::Value,
    pub(crate) created_at: String,
}

impl UserRecord {
    pub(crate) fn render(
        ctx: &loco_rs::app::AppContext,
        tenant_id: Uuid,
        user: crate::models::user_users::Model,
    ) -> Self {
        Self {
            user_id: user.id,
            yrn: user.yrn(tenant_id),
            tenant_id,
            email: user.email,
            user_name: user.user_name,
            session_seconds: user.session_seconds,
            resource_tags: user.resource_tags,
            created_at: crate::data::time::render(ctx, &user.created_at).to_rfc3339(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateUserRequest {
    /// Unique within the tenant, ignoring case: 1 to 64 characters from letters, digits and `+ = , . @ _ -`.
    pub(crate) user_name: String,
    /// At least 12 characters.
    pub(crate) password: String,
    /// Lifetime in seconds of sessions from password sign-in and access key exchange, from 1 hour to 90 days. Omit to use 12 hours.
    pub(crate) session_seconds: Option<i32>,
    /// Tags for the new user; `Name` is its display name.
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateUserRequest {
    /// Lifetime in seconds of sessions from password sign-in and access key exchange, from 1 hour to 90 days. Omit to keep the current value.
    pub(crate) session_seconds: Option<i32>,
    /// Tag changes; keys are compared ignoring case. Omitted keys stay unchanged; null removes a key.
    /// `Name` sets the display name. The user name and YRN do not change.
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateLoginProfileRequest {
    /// At least 12 characters.
    pub(crate) password: String,
    /// Required when the tenant root changes their own password, unless the account has none yet.
    /// Ignored for other users.
    pub(crate) current_password: Option<String>,
}
