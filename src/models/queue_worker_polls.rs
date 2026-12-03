//! Model for the existing worker-poll table retained in migration history.

use sea_orm::ActiveModelBehavior;

use super::_entities::queue_worker_polls::ActiveModel;

impl ActiveModelBehavior for ActiveModel {}
