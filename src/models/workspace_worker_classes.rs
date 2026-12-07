//! The `workspace_worker_classes` table.
//! Only the overlay reads and writes it, but every generated entity needs its own module so its `ActiveModelBehavior` is implemented in every build.

pub use crate::models::_entities::workspace_worker_classes::{ActiveModel, Entity, Model};

crate::models::stamped::stamped_behavior!(created, updated);
