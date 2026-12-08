//! The `template_reviews` table.
//! Only the overlay marketplace reads and writes it, but every generated entity needs its own module so its `ActiveModelBehavior` is implemented in every build.

pub use crate::models::_entities::template_reviews::{ActiveModel, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created, updated);
