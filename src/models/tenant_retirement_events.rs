//! The `tenant_retirement_events` table, the record of a tenant's retirement steps.
//! Its rows are written and read by the tenant retirement code.

pub use crate::models::_entities::tenant_retirement_events::{ActiveModel, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created);
