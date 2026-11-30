//! The webhook's replay and ordering guards, over this crate's own `stripe_events` table.
//!
//! Stripe retries deliveries and does not guarantee ordering, so the same event can arrive twice and an older one can arrive after a newer one.
//! These functions make applying an event idempotent and monotonic, and the controller asks here whether an event should be applied at all.

use sea_orm::{QuerySelect, QueryTrait, SelectExt};

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::stripe_events::{ActiveModel, Column, Entity};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder};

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

/// Whether `created` is older than the most recently applied event's `created` for the same `customer_id`.
///
/// A delayed delivery of a stale event must not undo a newer one that already landed for that customer.
pub async fn is_stale_for_customer(
    conn: &impl ConnectionTrait,
    customer_id: &str,
    created: DateTime<Utc>,
) -> Result<bool, YorishiroError> {
    let latest = Entity::find()
        .filter(Column::CustomerId.eq(customer_id))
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
        .filter(Column::EventType.eq("customer.subscription.deleted"))
        .exists(conn)
        .await
        .internal()
}

/// A cancellation must not clear a different subscription that took effect in the same second.
pub(super) async fn has_other_subscription(
    conn: &impl ConnectionTrait,
    customer_id: &str,
    subscription_id: &str,
    created: DateTime<Utc>,
) -> Result<bool, YorishiroError> {
    let canceled = Entity::find()
        .select_only()
        .column(Column::SubscriptionId)
        .filter(Column::CustomerId.eq(customer_id))
        .filter(Column::SubscriptionId.is_not_null())
        .filter(Column::EventType.eq("customer.subscription.deleted"));
    Entity::find()
        .filter(Column::CustomerId.eq(customer_id))
        .filter(Column::SubscriptionId.ne(subscription_id))
        .filter(Column::StripeCreated.eq(created))
        .filter(Column::EventType.is_in([
            "customer.subscription.created",
            "customer.subscription.updated",
        ]))
        .filter(Column::SubscriptionId.not_in_subquery(canceled.into_query()))
        .exists(conn)
        .await
        .internal()
}

/// Records that `event_id` has been applied, so a later retry or older event for `customer_id` is rejected by [`is_event_processed`] and [`is_stale_for_customer`].
///
/// `ON CONFLICT (event_id) DO NOTHING` tolerates duplicate inserts, and event application owns the surrounding transaction and customer lock.
///
pub async fn record_processed_event(
    conn: &impl ConnectionTrait,
    event_id: &str,
    event_type: &str,
    customer_id: Option<&str>,
    subscription_id: Option<&str>,
    created: DateTime<Utc>,
) -> Result<(), YorishiroError> {
    let active = ActiveModel {
        event_id: ActiveValue::Set(event_id.to_string()),
        event_type: ActiveValue::Set(event_type.to_string()),
        customer_id: ActiveValue::Set(customer_id.map(str::to_string)),
        subscription_id: ActiveValue::Set(subscription_id.map(str::to_string)),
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
