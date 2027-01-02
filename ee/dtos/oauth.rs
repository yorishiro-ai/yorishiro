use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "IdentityProviderRequest")]
pub(crate) struct SetIdentityProviderRequest {
    /// The OIDC issuer URL, exactly as the provider's discovery document names it.
    pub(crate) issuer_url: String,
    pub(crate) client_id: String,
    /// Stored encrypted and never returned.
    pub(crate) client_secret: String,
    /// The ID token claim whose value is the IAM user name.
    #[serde(default = "default_username_claim")]
    pub(crate) username_claim: String,
}

fn default_username_claim() -> String {
    "email".into()
}

#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "IdentityProviderResponse")]
pub(crate) struct IdentityProvider {
    pub(crate) issuer_url: String,
    pub(crate) client_id: String,
    pub(crate) username_claim: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AuthorizeParams {
    pub(crate) tenant_id: Uuid,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct CallbackPath {
    /// The tenant whose provider was given this redirect URI.
    pub(crate) tenant_id: Uuid,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct CallbackParams {
    pub(crate) code: Option<String>,
    pub(crate) state: Option<String>,
    pub(crate) error: Option<String>,
}
