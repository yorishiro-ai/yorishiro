//! Compute credit ledger for a workspace.
//!
//! Append-only ledger of earn and spend events, read here to list unsettled reservations.

use crate::models::_entities::compute_credit_ledger::{Column, Entity};

mod reservations;
pub use reservations::{OpenReservation, open_reservations};

crate::models::db_enum::db_enum! {
    /// Which kind of ledger event this row records.
    #[derive(Clone, Copy, Eq, PartialEq)]
    pub enum TransactionType {
        Earn = "earn",
        Spend = "spend",
    }
}
