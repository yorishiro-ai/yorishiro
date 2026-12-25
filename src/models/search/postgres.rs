//! PostgreSQL candidate retrieval: the workspace HNSW index selects candidates and the distance is the original full-precision cosine distance.

use super::{ANN_CANDIDATE_LIMIT, Excluded, SearchQuery, SearchRow, join_embedding, scoped_search};
use crate::error::{ResultExt, YorishiroError};
use crate::models::entity_embeddings::{PGVECTOR_HNSW_VECTOR_MAX_DIMS, hnsw_halfvec_dimensions};
use sea_orm::sea_query::{
    Alias, Expr, ExprTrait, Func, JoinType, Order, SelectStatement,
    extension::postgres::{PgBinOper, PgExpr},
};
use sea_orm::{ConnectionTrait, FromQueryResult, TransactionSession, TransactionTrait};
use serde_json::Value;
use uuid::Uuid;

/// `hnsw.ef_search` for dimension bands above pgvector's full-precision limit.
const EF_SEARCH_HIGH: i64 = 1000;
/// `hnsw.ef_search` for full-precision band searches.
const EF_SEARCH_BASE: i64 = 400;

/// Transaction-local GUCs every PostgreSQL search runs under.
///
/// `force_custom_plan` keeps the candidate query out of the plan cache.
/// `iterative_scan` lets the HNSW scan keep yielding rows until the candidate limit is satisfied.
///
fn search_settings(ef_search: i64) -> SelectStatement {
    use sea_orm::sea_query::Expr;

    let local = |name: &str, value: String| {
        crate::db::call(
            "set_config",
            [Expr::val(name), Expr::val(value), Expr::val(true)],
        )
    };
    crate::db::select_calls([
        local("plan_cache_mode", "force_custom_plan".into()),
        local("hnsw.ef_search", ef_search.to_string()),
        local("hnsw.iterative_scan", "relaxed_order".into()),
    ])
}

/// Fetches the nearest candidates under the transaction-local index settings.
pub(super) async fn candidates(
    conn: &(impl ConnectionTrait + TransactionTrait),
    workspace_id: Uuid,
    vector: Vec<f32>,
    query: &SearchQuery,
) -> Result<(Vec<SearchRow>, Option<Excluded>), YorishiroError> {
    let excluded = match &query.prefilter {
        Some(prefilter) => {
            Some(count_excluded(conn, workspace_id, vector.len(), query, prefilter).await?)
        }
        None => None,
    };
    let txn = conn.begin().await.internal()?;
    let ef_search = if vector.len() > PGVECTOR_HNSW_VECTOR_MAX_DIMS {
        EF_SEARCH_HIGH
    } else {
        EF_SEARCH_BASE
    };
    txn.execute_raw(sea_orm::DatabaseBackend::Postgres.build(&search_settings(ef_search)))
        .await
        .internal()?;
    let statement = vector_candidates(workspace_id, vector, query);
    let rows = SearchRow::find_by_statement(txn.get_database_backend().build(&statement))
        .all(&txn)
        .await
        .internal()?;
    // Roll back the read-only savepoint so settings do not leak to an outer RLS transaction.
    txn.rollback().await.internal()?;
    Ok((rows, excluded))
}

/// Counts the embedded records in scope that the default filter does not match.
async fn count_excluded(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    dimensions: usize,
    query: &SearchQuery,
    prefilter: &Value,
) -> Result<Excluded, YorishiroError> {
    let mut select = embedded_scope(workspace_id, dimensions, query);
    select
        .clear_selects()
        .expr_as(
            Expr::col((Alias::new("e"), Alias::new("id"))).count(),
            "count",
        )
        .and_where(
            Expr::col((Alias::new("e"), Alias::new("data")))
                .contains(Expr::val(prefilter.clone()))
                .not(),
        );
    let row = conn
        .query_one_raw(conn.get_database_backend().build(&select))
        .await
        .internal()?
        .ok_or_else(|| sea_orm::DbErr::Custom("count returned no row".into()))
        .internal()?;
    let count: i64 = row.try_get("", "count").internal()?;
    Ok(Excluded {
        count: count.cast_unsigned(),
        exact: true,
    })
}

/// The workspace's live records in scope that hold an embedding of the query's width.
fn embedded_scope(workspace_id: Uuid, dimensions: usize, query: &SearchQuery) -> SelectStatement {
    let embedding = Expr::col((Alias::new("ee"), Alias::new("embedding")));
    let mut select = scoped_search(workspace_id, query);
    join_embedding(
        &mut select,
        crate::models::entity_embeddings::TABLE,
        JoinType::InnerJoin,
    );
    select.and_where(Expr::col((Alias::new("ee"), Alias::new("workspace_id"))).eq(workspace_id));
    // A literal typmod and dimension predicate match workspace partial expression indexes.
    select.and_where(
        Func::cust(Alias::new("vector_dims"))
            .arg(embedding.clone())
            .eq(Expr::cust(dimensions.to_string())),
    );
    select.and_where(embedding.is_not_null());
    select
}

/// Original full-precision cosine distance between a stored embedding and a query vector.
fn original_distance(embedding: Expr, dimensions: usize, query: Expr) -> Expr {
    embedding
        .cast_as(Alias::new(format!("vector({dimensions})")))
        .binary(PgBinOper::CosineDistance, query)
}

/// The expression a workspace HNSW index ranks by, for the query's dimension band.
///
/// Normalizing keeps every value inside the half-float range, and cosine ranking is invariant under it.
fn hnsw_distance(embedding: Expr, query: Expr, dimensions: usize) -> Expr {
    let Some(index_dims) = hnsw_halfvec_dimensions(dimensions) else {
        return original_distance(embedding, dimensions, query);
    };
    let truncated = dimensions > index_dims;
    let truncated_side = |side: Expr| {
        if truncated {
            Func::cust(Alias::new("subvector"))
                .args([side, Expr::val(1), Expr::cust(index_dims.to_string())])
                .into()
        } else {
            side
        }
    };
    let normalized_side = |side: Expr| {
        Expr::from(Func::cust(Alias::new("l2_normalize")).arg(truncated_side(side)))
            .cast_as(Alias::new(format!("halfvec({index_dims})")))
    };
    normalized_side(embedding).binary(PgBinOper::CosineDistance, normalized_side(query))
}

/// The candidate query: nearest vectors by the workspace index expression, with the distance in original coordinates.
pub(super) fn vector_candidates(
    workspace_id: Uuid,
    vector: Vec<f32>,
    query: &SearchQuery,
) -> SelectStatement {
    let dimensions = vector.len();
    let embedding = Expr::col((Alias::new("ee"), Alias::new("embedding")));
    let distance = original_distance(
        embedding.clone(),
        dimensions,
        Expr::val(sea_orm::entity::prelude::PgVector::from(vector.clone())),
    );
    // The order expression is the index expression, while the distance column keeps original coordinates.
    let order = hnsw_distance(
        embedding,
        Expr::val(sea_orm::entity::prelude::PgVector::from(vector)),
        dimensions,
    );
    let mut knn = embedded_scope(workspace_id, dimensions, query);
    // Unlike the explicit filter below, the default filter narrows the candidates themselves, so it cannot be crowded out by the candidate limit.
    if let Some(prefilter) = &query.prefilter {
        knn.and_where(
            Expr::col((Alias::new("e"), Alias::new("data"))).contains(Expr::val(prefilter.clone())),
        );
    }
    // Project containment so filtering does not change the bounded ANN candidate set.
    let matches_filter = query.filter.as_ref().map_or_else(
        || Expr::val(true),
        |filter| {
            Expr::col((Alias::new("e"), Alias::new("data"))).contains(Expr::val(filter.clone()))
        },
    );
    knn.expr_as(distance, "distance")
        .expr_as(matches_filter, "matches_filter")
        .order_by_expr(order, Order::Asc)
        .limit(ANN_CANDIDATE_LIMIT.cast_unsigned());
    knn
}
