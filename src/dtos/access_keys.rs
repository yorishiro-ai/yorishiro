use crate::data::time::Timezone;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateAccessKeyRequest {
    pub(crate) name: String,
    /// Days the key stays valid (1 to 36600), or `"unlimited"` (default), which inherits any expiry of the issuing long-term key.
    /// A key issued with a long-term key cannot outlast it; one issued from a login session can.
    #[serde(default)]
    pub(crate) lifetime: crate::models::access_keys::AccessKeyLifetime,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AccessKeyIdPath {
    pub(crate) access_key_id: Uuid,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateAccessKeyRequest {
    pub(crate) name: Option<String>,
    /// The new expiry for a legacy key. New credentials have a fixed lifetime.
    /// Takes effect only with `replace_expires_at`; leave `expires_at` out to clear the expiry.
    pub(crate) expires_at: Option<DateTime<chrono::FixedOffset>>,
    #[serde(default)]
    pub(crate) replace_expires_at: bool,
    /// `false` disables the key so it no longer authenticates; `true` enables it again.
    pub(crate) enabled: Option<bool>,
}

impl UpdateAccessKeyRequest {
    pub(crate) fn into_change(self) -> crate::models::access_keys::AccessKeyChange {
        crate::models::access_keys::AccessKeyChange {
            name: self.name,
            expires_at: self.expires_at,
            replace_expires_at: self.replace_expires_at,
            enabled: self.enabled,
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AccessKeyRecord {
    #[serde(rename = "access_key_id")]
    pub(crate) id: Uuid,
    pub(crate) prefix: String,
    pub(crate) name: String,
    pub(crate) created_at: DateTime<Timezone>,
    pub(crate) last_used_at: Option<DateTime<Timezone>>,
    #[serde(flatten)]
    pub(crate) grant: crate::models::access_keys::KeyGrant,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct CreateAccessKeyResponse {
    #[serde(rename = "access_key_id")]
    pub(crate) id: Uuid,
    pub(crate) prefix: String,
    /// The secret is returned once, with the public ID used for HTTP Basic.
    pub(crate) credentials: AccessKeyCredentials,
    pub(crate) name: String,
    pub(crate) created_at: DateTime<Timezone>,
    #[serde(flatten)]
    pub(crate) grant: crate::models::access_keys::KeyGrant,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AccessKeyCredentials {
    #[serde(rename = "YORISHIRO_ACCESS_KEY_ID")]
    pub(crate) key_id: String,
    #[serde(rename = "YORISHIRO_SECRET_ACCESS_KEY")]
    pub(crate) secret: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct ListAccessKeysResponse {
    pub(crate) keys: Vec<AccessKeyRecord>,
}
