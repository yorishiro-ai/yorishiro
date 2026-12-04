//! Append-only credit reservations and settlement.

use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::compute_credit_ledger::Model;

use super::{Column, Entity, TransactionType, balance, insert_row};

#[derive(Debug, PartialEq, Eq)]
pub enum Reservation {
    Created,
    Existing,
    Settled,
    Insufficient,
}

#[derive(FromQueryResult, serde::Serialize)]
pub struct OpenReservation {
    pub reservation_id: Uuid,
    pub reserved_credits: i64,
}

/// Lists unsettled reservations for reconciliation, ordered by stable work ID.
pub async fn open_reservations(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
    page: crate::models::pagination::ListParams,
) -> Result<Vec<OpenReservation>, YorishiroError> {
    let settled = Query::select()
        .column(Column::ReservationId)
        .from(Entity)
        .and_where(Column::WorkspaceId.eq(workspace_id))
        .and_where(Column::ReservationId.is_not_null())
        .and_where(Column::TransactionType.eq(TransactionType::Earn.as_db_str()))
        .to_owned();
    Entity::find()
        .select_only()
        .column(Column::ReservationId)
        .column_as(
            Expr::val(0_i64).sub(Expr::col(Column::Amount)),
            "reserved_credits",
        )
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::ReservationId.is_not_null())
        .filter(Column::TransactionType.eq(TransactionType::Spend.as_db_str()))
        .filter(Expr::col(Column::ReservationId).not_in_subquery(settled))
        .order_by_asc(Column::ReservationId)
        .limit(page.limit())
        .offset(page.offset())
        .into_model::<OpenReservation>()
        .all(db)
        .await
        .internal()
}

/// Reserves credits under a stable work ID.
/// Replaying an accepted reservation classifies the existing reservation without another debit.
pub async fn reserve(
    db: &DatabaseConnection,
    workspace_id: Uuid,
    reservation_id: Uuid,
    amount: i64,
) -> Result<Reservation, YorishiroError> {
    if amount <= 0 {
        return Err(conflict("reservation amount must be positive"));
    }
    let txn = lock_balance(db, workspace_id).await?;
    if let Some(existing) =
        event(&txn, workspace_id, reservation_id, TransactionType::Spend).await?
    {
        if existing.amount != -amount {
            return Err(conflict("reservation already records a different amount"));
        }
        let settled = event(&txn, workspace_id, reservation_id, TransactionType::Earn)
            .await?
            .is_some();
        txn.commit().await.internal()?;
        return Ok(if settled {
            Reservation::Settled
        } else {
            Reservation::Existing
        });
    }
    if balance(&txn, workspace_id).await? < amount {
        txn.rollback().await.internal()?;
        return Ok(Reservation::Insufficient);
    }
    insert_row(
        &txn,
        workspace_id,
        -amount,
        TransactionType::Spend,
        Some(reservation_id),
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(Reservation::Created)
}

/// Finalizes a reservation exactly once, returning unused credits to the ledger.
/// A zero actual charge releases the whole reservation.
pub async fn settle(
    db: &DatabaseConnection,
    workspace_id: Uuid,
    reservation_id: Uuid,
    actual: i64,
) -> Result<(), YorishiroError> {
    let txn = lock_balance(db, workspace_id).await?;
    let reserved = event(&txn, workspace_id, reservation_id, TransactionType::Spend)
        .await?
        .ok_or_else(|| YorishiroError::not_found("credit reservation not found"))?;
    let amount = reserved
        .amount
        .checked_neg()
        .filter(|amount| *amount > 0)
        .ok_or_else(|| YorishiroError::Internal("invalid reserved credit ledger amount".into()))?;
    if !(0..=amount).contains(&actual) {
        return Err(conflict(
            "actual charge must be between zero and the reserved amount",
        ));
    }
    let refund = amount - actual;
    if let Some(existing) = event(&txn, workspace_id, reservation_id, TransactionType::Earn).await?
    {
        if existing.amount != refund {
            return Err(conflict(
                "reservation already settled with a different charge",
            ));
        }
    } else {
        // A zero refund still records settlement, so a later cancellation cannot reverse it.
        insert_row(
            &txn,
            workspace_id,
            refund,
            TransactionType::Earn,
            Some(reservation_id),
        )
        .await?;
    }
    txn.commit().await.internal()
}

async fn lock_balance(
    db: &DatabaseConnection,
    workspace_id: Uuid,
) -> Result<DatabaseTransaction, YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::db::lock_for_update(&txn, &format!("compute-credit:{workspace_id}"))
        .await
        .internal()?;
    Ok(txn)
}

async fn event(
    txn: &DatabaseTransaction,
    workspace_id: Uuid,
    reservation_id: Uuid,
    kind: TransactionType,
) -> Result<Option<Model>, YorishiroError> {
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::ReservationId.eq(reservation_id))
        .filter(Column::TransactionType.eq(kind.as_db_str()))
        .one(txn)
        .await
        .internal()
}

fn conflict(message: &str) -> YorishiroError {
    YorishiroError::Conflict {
        message: message.into(),
    }
}
