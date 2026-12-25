//! The `schema_trial_sightings` table: each time a trial's subject was needed, in which scene and why.
//!
//! `schema_trials` owns the reads and writes, since a sighting has no meaning without its trial.

pub use super::_entities::schema_trial_sightings::{ActiveModel, Column, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created);
