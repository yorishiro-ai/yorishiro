//! The `compute_nodes` table.

pub use crate::models::_entities::compute_nodes::{ActiveModel, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created, updated);
