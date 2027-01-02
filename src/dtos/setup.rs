use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SetupStatusResponse {
    /// True when the wizard is enabled and no tenant exists yet: the client should show the setup form instead of the login form.
    pub(crate) setup_required: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SetupRequest {
    pub(crate) email: String,
    pub(crate) password: String,
    /// Tags for the owner account; `Name` is its display name.
    #[serde(default)]
    pub(crate) resource_tags: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SetupResponse {
    pub(crate) user_id: Uuid,
    pub(crate) email: String,
    pub(crate) tenant_id: Uuid,
    #[schemars(
        description = "A temporary root key for initial setup only, not for routine use. Create an IAM user, then sign in as that user and issue a long-term key to work with."
    )]
    pub(crate) access_key: String,
}
