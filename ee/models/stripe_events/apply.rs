//! Transactional application of verified billing events.

use chrono::{DateTime, Utc};
use loco_rs::app::AppContext;
use sea_orm::ConnectionTrait;
use serde_json::Value;
use uuid::Uuid;

use crate::db;
use crate::edition::ee::data::{plan::Plan, stripe::StripeConfig};
use crate::edition::ee::dtos::stripe::VerifiedStripeEvent;
use crate::edition::ee::models::{stripe_events, tenant_billing};
use crate::error::{ResultExt, YorishiroError};

use super::EventKind;

fn unlinked_customer() -> YorishiroError {
    YorishiroError::BackendUnavailable {
        message: "subscription customer is not linked yet; retry after checkout completes".into(),
    }
}

struct SubscriptionChange<'a> {
    tenant_id: Uuid,
    customer_id: &'a str,
    plan: Option<Plan>,
}

async fn subscription_change<'a>(
    txn: &impl ConnectionTrait,
    config: &StripeConfig,
    object: &Value,
    customer_id: &'a str,
    subscription_id: Option<&str>,
    kind: EventKind,
) -> Result<Option<SubscriptionChange<'a>>, YorishiroError> {
    let deleted = matches!(kind, EventKind::SubscriptionDeleted);
    if !deleted
        && let Some(subscription_id) = subscription_id
        && stripe_events::was_canceled(txn, customer_id, subscription_id).await?
    {
        return Ok(None);
    }
    let tenant = tenant_billing::get_by_stripe_customer(txn, customer_id)
        .await?
        .ok_or_else(unlinked_customer)?;
    // `past_due` keeps its plan while Stripe is still retrying the payment.
    let entitled = matches!(
        object.get("status").and_then(Value::as_str),
        Some("active" | "trialing" | "past_due")
    );
    let plan = if deleted {
        None
    } else if !entitled {
        Some(Plan::Free)
    } else {
        let Some(plan) = object
            .pointer("/items/data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.pointer("/price/id").and_then(Value::as_str))
            .find_map(|id| Plan::from_stripe_price_id(id, &config.price_mapping))
        else {
            tracing::warn!(customer_id, "subscription event without a mapped price id");
            return Ok(None);
        };
        Some(plan)
    };
    Ok(Some(SubscriptionChange {
        tenant_id: tenant.tenant_id,
        customer_id,
        plan,
    }))
}

/// The webhook is anonymous, so this note is what puts the change in the tenant's audit trail.
fn note_plan_change((tenant_id, plan): (Uuid, Plan)) {
    crate::controllers::middleware::access_log::noted(
        crate::models::iam::policy::Action::UpdateTenant,
        &serde_json::json!({"tenant_id": tenant_id, "plan": plan.as_str()}),
    );
}

/// Applies a verified Stripe event to the tenant model.
///
/// The checkout session that starts a subscription carries the tenant id as `client_reference_id`.
/// `link_stripe_customer` records it so later subscription events, keyed only by Stripe customer id, resolve to the tenant.
///
/// Idempotency and ordering are enforced inside one transaction.
/// A duplicate delivery, or one older than an event already applied for the same subscription, is accepted so Stripe stops retrying, but it is not applied again.
///
/// Everything runs in one `DatabaseTransaction`, so the advisory lock releases on commit or rollback.
pub(crate) async fn apply_stripe_event(
    ctx: &AppContext,
    config: &StripeConfig,
    event: VerifiedStripeEvent,
) -> Result<(), YorishiroError> {
    let txn = db::begin_write(&ctx.db).await.internal()?;

    let Some(created) = DateTime::<Utc>::from_timestamp(event.created, 0) else {
        tracing::warn!(
            event_id = event.id,
            created = event.created,
            "ignoring a Stripe event with an unrepresentable `created` timestamp"
        );
        return Ok(());
    };
    // Only subscription events are ordered per customer.
    // `checkout.session.completed` is a one-time link event outside that stream.
    let kind = EventKind::from_db_str(&event.event_type);
    let object = &event.data.object;
    let is_subscription = matches!(
        kind,
        Some(
            EventKind::SubscriptionCreated
                | EventKind::SubscriptionUpdated
                | EventKind::SubscriptionDeleted
        )
    );
    let customer_id = is_subscription
        .then(|| object.get("customer").and_then(Value::as_str))
        .flatten();
    let subscription_id = customer_id.and_then(|_| object.get("id").and_then(Value::as_str));

    // Serializes concurrent deliveries for one customer, so the second sees the first's write only after it commits.
    if let Some(customer_id) = customer_id {
        db::lock_for_update(&txn, &format!("stripe-customer:{customer_id}"))
            .await
            .internal()?;
    }

    if stripe_events::is_event_processed(&txn, &event.id).await? {
        tracing::info!(
            event_id = event.id,
            "ignoring already-processed Stripe event"
        );
        return Ok(());
    }

    if let Some(customer_id) = customer_id
        && stripe_events::is_stale_for_subscription(&txn, customer_id, subscription_id, created)
            .await?
    {
        tracing::info!(
            event_id = event.id,
            customer_id,
            "ignoring a Stripe event older than the last one applied for this subscription"
        );
        return Ok(());
    }

    let billing = match kind {
        Some(EventKind::CheckoutCompleted) => {
            let (Some(tenant_id), Some(customer_id)) = (
                object
                    .get("client_reference_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok()),
                object.get("customer").and_then(|v| v.as_str()),
            ) else {
                tracing::warn!("checkout.session.completed missing client_reference_id/customer");
                return Ok(());
            };
            tenant_billing::link_stripe_customer(&txn, tenant_id, customer_id).await?;
            None
        }
        Some(kind) => {
            let customer_id = customer_id.ok_or_else(unlinked_customer)?;
            let Some(change) =
                subscription_change(&txn, config, object, customer_id, subscription_id, kind)
                    .await?
            else {
                return Ok(());
            };
            Some(change)
        }
        None => None,
    };

    stripe_events::record_processed_event(
        &txn,
        &event.id,
        &event.event_type,
        customer_id,
        subscription_id,
        created,
        billing.as_ref().and_then(|change| change.plan),
    )
    .await?;
    let changed = if let Some(change) = billing {
        let plan = if subscription_id.is_some() {
            stripe_events::surviving_plan(&txn, change.customer_id).await?
        } else {
            change.plan.unwrap_or(Plan::Free)
        };
        tenant_billing::set_plan(&txn, change.tenant_id, plan.as_str()).await?;
        Some((change.tenant_id, plan))
    } else {
        None
    };
    txn.commit().await.internal()?;
    changed.into_iter().for_each(note_plan_change);
    Ok(())
}
