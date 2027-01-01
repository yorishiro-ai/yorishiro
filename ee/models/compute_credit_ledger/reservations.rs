//! Reads of unsettled credit reservations.

use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
    QuerySelect,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};

use super::{Column, Entity, TransactionType};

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
