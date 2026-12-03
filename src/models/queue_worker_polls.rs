//! Latest successful queue poll for each exact consumer tag.

use std::collections::BTreeSet;

use loco_rs::app::AppContext;
use loco_rs::config::QueueConfig;
use sea_orm::entity::prelude::*;
use sea_orm::{ExprTrait, Set, sea_query::OnConflict};
use serde::Serialize;

use super::_entities::queue_worker_polls::{ActiveModel, Column, Entity};

const MIN_RECENT_SECONDS: i64 = 20;
const MISSED_POLLS_BEFORE_STALE: i64 = 3;

impl ActiveModelBehavior for ActiveModel {}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PollStatus {
    Unknown,
    Recent,
    Stale,
}

pub(crate) async fn record(
    db: &impl ConnectionTrait,
    tags: &[String],
    observed_at: DateTimeWithTimeZone,
) -> Result<(), DbErr> {
    // Consistent tag order prevents competing multi-target workers from taking locks in reverse order.
    let tags: BTreeSet<_> = tags.iter().collect();
    Entity::insert_many(tags.into_iter().map(|tag| ActiveModel {
        tag: Set(tag.clone()),
        last_poll_at: Set(observed_at),
    }))
    .on_conflict(
        OnConflict::column(Column::Tag)
            .update_column(Column::LastPollAt)
            .action_and_where(Expr::col((Entity, Column::LastPollAt)).lt(observed_at))
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

pub(super) async fn observe(
    ctx: &AppContext,
    tag: Option<&str>,
    now: DateTimeWithTimeZone,
) -> Result<(PollStatus, Option<DateTimeWithTimeZone>), DbErr> {
    let (Some(tag), Some(queue)) = (tag, ctx.config.queue.as_ref()) else {
        return Ok((PollStatus::Unknown, None));
    };
    let Some(poll) = Entity::find_by_id(tag).one(&ctx.db).await? else {
        return Ok((PollStatus::Unknown, None));
    };
    let interval = match queue {
        QueueConfig::Postgres(queue) => queue.poll_interval_sec,
        QueueConfig::Sqlite(queue) => queue.poll_interval_sec,
        _ => 1,
    };
    // Allow for the recording interval and multiple polls before treating the observation as stale.
    let max_age = chrono::TimeDelta::seconds(std::cmp::max(
        i64::from(interval) * MISSED_POLLS_BEFORE_STALE,
        MIN_RECENT_SECONDS,
    ));
    let status = if now.signed_duration_since(poll.last_poll_at) <= max_age {
        PollStatus::Recent
    } else {
        PollStatus::Stale
    };
    Ok((status, Some(poll.last_poll_at)))
}
