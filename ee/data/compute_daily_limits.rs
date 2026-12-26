use std::{collections::HashMap, sync::Arc};

use loco_rs::config::Config;
use uuid::Uuid;

#[derive(Clone)]
pub struct DailyTokenLimits(Arc<HashMap<Uuid, i64>>);

impl DailyTokenLimits {
    pub fn from_config(config: &Config) -> loco_rs::Result<Self> {
        let limits: HashMap<Uuid, i64> = config
            .initializers
            .as_ref()
            .and_then(|values| values.get("compute_daily_token_limits"))
            .map(|value| match value {
                // YAML, a superset of JSON, keeps a mapping with unquoted UUID keys valid.
                serde_json::Value::String(text) => {
                    serde_yaml::from_str(text).map_err(loco_rs::Error::wrap)
                }
                value => serde_json::from_value(value.clone()).map_err(loco_rs::Error::wrap),
            })
            .transpose()?
            .unwrap_or_default();
        if limits.values().any(|&limit| limit < 0) {
            return Err(loco_rs::Error::Message(
                "initializers.compute_daily_token_limits requires nonnegative limits".into(),
            ));
        }
        Ok(Self(Arc::new(limits)))
    }

    pub(crate) fn for_tenant(&self, tenant_id: Uuid) -> Option<i64> {
        self.0.get(&tenant_id).copied()
    }
}
