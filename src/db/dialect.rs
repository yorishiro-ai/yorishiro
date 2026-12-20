//! Expressions whose spelling depends on the database backend.
//!
//! Callers name the operation, not the backend: each function keeps the PostgreSQL and SQLite
//! forms together so a query never branches on the database itself.

use sea_orm::sea_query::{Alias, Expr, Func, SimpleExpr};
use sea_orm::{ConnectionTrait, DatabaseBackend};

use super::is_sqlite;

/// Reads the JSON field `key` out of a JSON or text column.
pub(crate) fn json_field(conn: &impl ConnectionTrait, column: Expr, key: &str) -> SimpleExpr {
    use sea_orm::sea_query::extension::{postgres::PgExpr, sqlite::SqliteExpr};

    match conn.get_database_backend() {
        DatabaseBackend::Postgres => PgExpr::cast_json_field(column, key),
        _ => SqliteExpr::cast_json_field(column, key),
    }
}

/// An expression comparable as an instant.
///
/// SQLite stores timestamps as text in several accepted formats, so it compares through
/// `julianday`; PostgreSQL compares its timestamp types directly.
pub(crate) fn instant(conn: &impl ConnectionTrait, expr: SimpleExpr) -> SimpleExpr {
    if is_sqlite(conn) {
        Func::cust(Alias::new("julianday")).arg(expr).into()
    } else {
        expr
    }
}
