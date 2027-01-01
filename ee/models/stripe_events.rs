//! The webhook's replay and ordering guards, over this crate's own `stripe_events` table.
//!
//! Stripe retries deliveries and does not guarantee ordering, so the same event can arrive twice and an older one can arrive after a newer one.
//! These functions make applying an event idempotent and monotonic, and the controller asks here whether an event should be applied at all.

use std::collections::HashSet;

use sea_orm::{QuerySelect, QueryTrait, SelectExt};

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::stripe_events::{ActiveModel, Column, Entity};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder};

use crate::edition::ee::data::plan::Plan;
use crate::models::db_enum::db_enum;

db_enum! {
    #[derive(Clone, Copy)]
    pub(super) enum EventKind {
        CheckoutCompleted = "checkout.session.completed",
        SubscriptionCreated = "customer.subscription.created",
        SubscriptionUpdated = "customer.subscription.updated",
        SubscriptionDeleted = "customer.subscription.deleted",
    }
}

pub async fn is_event_processed(
    conn: &impl ConnectionTrait,
    event_id: &str,
) -> Result<bool, YorishiroError> {
    Entity::find()
        .filter(Column::EventId.eq(event_id))
        .exists(conn)
        .await
        .internal()
}

/// Ignore a stale update or cancellation for this subscription, not for an unrelated subscription.
pub(super) async fn is_stale_for_subscription(
    conn: &impl ConnectionTrait,
    customer_id: &str,
    subscription_id: Option<&str>,
    created: DateTime<Utc>,
) -> Result<bool, YorishiroError> {
    let events = Entity::find().filter(Column::CustomerId.eq(customer_id));
    let events = match subscription_id {
        Some(id) => events.filter(Column::SubscriptionId.eq(id)),
        None => events,
    };
    let latest = events
        .order_by_desc(Column::StripeCreated)
        .one(conn)
        .await
        .internal()?;
    Ok(latest.is_some_and(|row| created < row.stripe_created))
}

pub(super) async fn was_canceled(
    conn: &impl ConnectionTrait,
    customer_id: &str,
    subscription_id: &str,
) -> Result<bool, YorishiroError> {
    Entity::find()
        .filter(Column::CustomerId.eq(customer_id))
        .filter(Column::SubscriptionId.eq(subscription_id))
        .filter(Column::EventType.eq(EventKind::SubscriptionDeleted.as_db_str()))
        .exists(conn)
        .await
        .internal()
}

/// Picks the latest paid plan among the latest known states of the surviving subscriptions.
/// Stripe does not order events within a second: an update follows the creation, and event ID breaks the remaining ties consistently across deliveries.
pub(super) async fn surviving_plan(
    conn: &impl ConnectionTrait,
    customer_id: &str,
) -> Result<Plan, YorishiroError> {
    let canceled = Entity::find()
        .select_only()
        .column(Column::SubscriptionId)
        .filter(Column::CustomerId.eq(customer_id))
        .filter(Column::SubscriptionId.is_not_null())
        .filter(Column::EventType.eq(EventKind::SubscriptionDeleted.as_db_str()));
    let events = Entity::find()
        .filter(Column::CustomerId.eq(customer_id))
        .filter(Column::SubscriptionId.is_not_null())
        .filter(Column::SubscriptionPlan.is_not_null())
        .filter(Column::EventType.is_in([
            EventKind::SubscriptionCreated.as_db_str(),
            EventKind::SubscriptionUpdated.as_db_str(),
        ]))
        .filter(Column::SubscriptionId.not_in_subquery(canceled.into_query()))
        .order_by_desc(Column::StripeCreated)
        .order_by_desc(Column::EventType)
        .order_by_desc(Column::EventId)
        .all(conn)
        .await
        .internal()?;
    let mut seen = HashSet::new();
    for event in events {
        if !seen.insert(event.subscription_id) {
            continue;
        }
        if let Some(plan) = event.subscription_plan {
            let plan = Plan::from_db_str(&plan)?;
            if plan != Plan::Free {
                return Ok(plan);
            }
        }
    }
    Ok(Plan::Free)
}

/// Records that `event_id` has been applied, together with the plan established by a paid update.
///
/// `ON CONFLICT (event_id) DO NOTHING` tolerates duplicate inserts, and event application owns the surrounding transaction and customer lock.
pub(super) async fn record_processed_event(
    conn: &impl ConnectionTrait,
    event_id: &str,
    event_type: &str,
    customer_id: Option<&str>,
    subscription_id: Option<&str>,
    created: DateTime<Utc>,
    plan: Option<Plan>,
) -> Result<(), YorishiroError> {
    let active = ActiveModel {
        event_id: ActiveValue::Set(event_id.to_string()),
        event_type: ActiveValue::Set(event_type.to_string()),
        customer_id: ActiveValue::Set(customer_id.map(str::to_string)),
        subscription_id: ActiveValue::Set(subscription_id.map(str::to_string)),
        subscription_plan: ActiveValue::Set(plan.map(|plan| plan.as_str().to_owned())),
        stripe_created: ActiveValue::Set(created.into()),
        ..Default::default()
    };
    // `Entity::insert` skips model hooks, so run `before_save` for the timestamp.
    let active = sea_orm::ActiveModelBehavior::before_save(active, conn, true)
        .await
        .internal()?;
    Entity::insert(active)
        .on_conflict_do_nothing()
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

mod apply;
pub(crate) use apply::apply_stripe_event;
