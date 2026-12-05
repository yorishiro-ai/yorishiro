//! Tenant-scoped daily reservations for contributed compute.

use chrono::{DateTime, FixedOffset, Utc};
use sea_orm::sea_query::{Expr, ExprTrait, Func};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter, QuerySelect, Set,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::compute_daily_token_usage::{ActiveModel, Column, Entity, Model};

#[derive(Debug, PartialEq, Eq)]
pub enum Reservation {
    Admitted,
    Exhausted,
    Settled,
}

/// Reserves the server-calculated cost once per logical chunk.
///
/// Call in the transaction that admits a new attempt, after locking and validating the chunk.
/// A replay of a live attempt does not reserve again, even if UTC midnight has passed.
pub async fn reserve(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    chunk_id: Uuid,
    tokens: i64,
    limit: i64,
    now: DateTime<FixedOffset>,
) -> Result<Reservation, YorishiroError> {
    if tokens < 0 || limit < 0 {
        return Err(conflict("daily token amounts must be nonnegative"));
    }
    lock_tenant(txn, tenant_id).await?;
    let day = now.with_timezone(&Utc).date_naive();
    let existing = find(txn, tenant_id, chunk_id).await?;
    if let Some(row) = &existing {
        if row.actual_tokens.is_some() {
            return Ok(Reservation::Settled);
        }
        if row.reserved_tokens != tokens {
            return Err(conflict("chunk already reserves a different token count"));
        }
        if row.usage_day == day {
            return Ok(Reservation::Admitted);
        }
        if row.usage_day > day {
            return Ok(Reservation::Exhausted);
        }
    }
    let used = Entity::find()
        .select_only()
        .column_as(
            Expr::expr(Func::sum(Func::coalesce([
                Expr::col(Column::ActualTokens),
                Expr::col(Column::ReservedTokens),
            ])))
            .cast_as("bigint"),
            "used",
        )
        .filter(Column::TenantId.eq(tenant_id))
        .filter(Column::UsageDay.eq(day))
        .into_tuple::<Option<i64>>()
        .one(txn)
        .await
        .internal()?
        .flatten()
        .unwrap_or_default();
    if tokens > limit.saturating_sub(used) {
        return Ok(Reservation::Exhausted);
    }
    if let Some(row) = existing {
        let mut active = ActiveModel::from(row);
        active.usage_day = Set(day);
        active.update(txn).await.internal()?;
    } else {
        ActiveModel {
            chunk_id: Set(chunk_id),
            tenant_id: Set(tenant_id),
            usage_day: Set(day),
            reserved_tokens: Set(tokens),
            actual_tokens: Set(None),
        }
        .insert(txn)
        .await
        .internal()?;
    }
    Ok(Reservation::Admitted)
}

/// Records the server count captured at admission, in the transaction that completes the chunk.
pub async fn settle(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    chunk_id: Uuid,
) -> Result<(), YorishiroError> {
    lock_tenant(txn, tenant_id).await?;
    // An ungoverned chunk has no reservation to settle.
    let Some(row) = find(txn, tenant_id, chunk_id).await? else {
        return Ok(());
    };
    if row.actual_tokens.is_some() {
        return Ok(());
    }
    let tokens = row.reserved_tokens;
    let mut active = ActiveModel::from(row);
    active.actual_tokens = Set(Some(tokens));
    active.update(txn).await.internal()?;
    Ok(())
}

async fn find(
    txn: &DatabaseTransaction,
    tenant_id: Uuid,
    chunk_id: Uuid,
) -> Result<Option<Model>, YorishiroError> {
    Entity::find_by_id(chunk_id)
        .filter(Column::TenantId.eq(tenant_id))
        .one(txn)
        .await
        .internal()
}

async fn lock_tenant(txn: &DatabaseTransaction, tenant_id: Uuid) -> Result<(), YorishiroError> {
    crate::db::lock_for_update(txn, &format!("compute-daily-tokens:{tenant_id}"))
        .await
        .internal()
}

fn conflict(message: &str) -> YorishiroError {
    YorishiroError::Conflict {
        message: message.into(),
    }
}
