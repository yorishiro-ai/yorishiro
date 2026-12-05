//! The `compute_daily_token_usage` table.

pub use super::_entities::compute_daily_token_usage::Column;
pub use super::_entities::compute_daily_token_usage::{ActiveModel, Entity, Model};
use sea_orm::entity::prelude::*;

impl ActiveModelBehavior for ActiveModel {}
