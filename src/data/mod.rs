//! Typed settings and static data: configuration, environment, time zone, timeouts, quotas and the official templates.

pub mod config;
pub(crate) mod env;
pub(crate) mod quotas;
pub mod settings;
pub(crate) mod templates;
pub(crate) mod tenant_policy;
pub mod time;
