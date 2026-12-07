//! The `entity_column_preferences` table, which holds per-workspace column choices for the Entities table.

pub use crate::models::_entities::entity_column_preferences::{ActiveModel, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created, updated);
