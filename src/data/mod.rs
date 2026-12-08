//! Typed settings and static data: configuration, environment, time zone, timeouts and quotas.

pub mod config;
pub(crate) mod env;
pub(crate) mod quotas;
pub mod settings;
pub(crate) mod tenant_policy;
pub mod time;
