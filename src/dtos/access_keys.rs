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
    /// Days the key stays valid (1 to 36600), or `"unlimited"` (default).
    /// A delegated credential bounds the new key's expiry. With `"unlimited"` the new key inherits that expiry.
    /// Direct sign-in does not impose this bound.
    #[serde(default)]
    pub(crate) lifetime: crate::models::access_keys::AccessKeyLifetime,
    /// Legacy display name; sent as the `Name` tag instead.
    #[serde(default)]
    #[schemars(skip)]
    pub(crate) name: Option<String>,
}

impl CreateAccessKeyRequest {
    pub(crate) fn take_resource_tags(&mut self) -> BTreeMap<String, String> {
        crate::dtos::legacy::name_into_tags(&mut self.resource_tags, "name", self.name.take());
        std::mem::take(&mut self.resource_tags)
    }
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
    /// Legacy display name; sent as the `Name` tag instead.
    #[serde(default)]
    #[schemars(skip)]
    pub(crate) name: Option<String>,
}

impl UpdateAccessKeyRequest {
    pub(crate) fn into_change(mut self) -> crate::models::access_keys::AccessKeyChange {
        crate::dtos::legacy::name_change_into_tags(
            &mut self.resource_tags,
            "name",
            self.name.take(),
        );
        crate::models::access_keys::AccessKeyChange {
            resource_tags: self.resource_tags,
            enabled: self.enabled,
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
