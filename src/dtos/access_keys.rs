use std::collections::BTreeMap;

use crate::data::time::Timezone;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateAccessKeyRequest {
    /// Tags for the new key; `Name` is its display name.
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct AccessKeyIdPath {
    pub(crate) access_key_id: Uuid,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateAccessKeyRequest {
    /// Case-sensitive tag changes; omission keeps a key and null removes it.
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, Option<String>>,
    /// `false` disables the key so it no longer authenticates; `true` enables it again.
    pub(crate) enabled: Option<bool>,
}

impl From<UpdateAccessKeyRequest> for crate::models::access_keys::AccessKeyChange {
    fn from(request: UpdateAccessKeyRequest) -> Self {
        Self {
            resource_tags: request.resource_tags,
            enabled: request.enabled,
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AccessKeyRecord {
    #[serde(rename = "access_key_id")]
    pub(crate) id: Uuid,
    pub(crate) prefix: String,
    #[schemars(with = "BTreeMap<String, String>")]
    pub(crate) resource_tags: serde_json::Value,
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
    #[schemars(with = "BTreeMap<String, String>")]
    pub(crate) resource_tags: serde_json::Value,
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
