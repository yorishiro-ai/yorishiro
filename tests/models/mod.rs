mod query_embedding_requests;
mod queue_job_lifecycles;

mod iam;
#[cfg(feature = "enterprise")]
mod inference_jobs;
#[cfg(feature = "enterprise")]
mod inference_proposals;
mod search;
mod system_maintenance;
mod template_templates;
mod tenancy;

mod entity_entities;
mod schema_schemas;
mod tenant_tenants;
mod workspace_llm_keys;
