//! Enterprise model operations, mirroring the base model paths for shared functionality.
//!
//! Base models are reached through `crate::models`; schema origin operations live under `schema_schemas::origin`.

pub mod compute_chunks;
pub mod compute_credit_ledger;
pub mod compute_daily_token_usage;
pub mod compute_nodes;
pub(crate) mod stamped;
pub mod stripe_events;
pub mod tenant_billing;

pub mod marketplace;
pub mod schema_schemas;
pub mod template_templates;
pub mod workspace_schema_forks;

pub mod entity_column_preferences;
pub mod entity_entities;
pub mod inference_jobs;
pub mod inference_proposals;

pub mod workspace_embedding_keys;
pub mod workspace_llm_keys;
pub mod workspace_worker_classes;

pub(crate) mod iam;
pub mod user_users;
