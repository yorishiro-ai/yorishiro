//! The `before_save` hook the tables share: the application stamps ids and timestamps, since no database default or trigger supplies them.
//!
//! `stamped_behavior!(id, created, updated)` names the columns a table has; `created` is stamped only on insert.

macro_rules! stamp {
    ($this:ident, $insert:ident, id) => {
        if $this.id.is_not_set() {
            $this.id = sea_orm::ActiveValue::Set(crate::db::new_id());
        }
    };
    ($this:ident, $insert:ident, ordered_id) => {
        if $this.id.is_not_set() {
            $this.id = sea_orm::ActiveValue::Set(crate::db::ordered_id());
        }
    };
    ($this:ident, $insert:ident, created) => {
        $this.created_at = crate::db::stamped_created_at($insert, $this.created_at);
    };
    ($this:ident, $insert:ident, updated) => {
        $this.updated_at = crate::db::stamped_updated_at($this.updated_at);
    };
    ($this:ident, $insert:ident, updated_optional) => {
        $this.updated_at = crate::db::stamped_updated_at_optional($this.updated_at);
    };
}

macro_rules! stamped_behavior {
    ($($field:ident),+) => {
        #[loco_rs::prelude::async_trait]
        impl sea_orm::ActiveModelBehavior for ActiveModel {
            async fn before_save<C>(self, _db: &C, insert: bool) -> Result<Self, sea_orm::DbErr>
            where
                C: sea_orm::ConnectionTrait,
            {
                let mut this = self;
                $(crate::models::stamped::stamp!(this, insert, $field);)+
                Ok(this)
            }
        }
    };
}

pub(crate) use {stamp, stamped_behavior};
