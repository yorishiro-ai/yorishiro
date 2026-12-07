//! The `inference_jobs` table.

pub use crate::models::_entities::inference_jobs::{ActiveModel, Column, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created, updated);
