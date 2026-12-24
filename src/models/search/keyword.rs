//! Keyword search: a case-insensitive substring match over the entity's stored data.
//!
//! It needs no embedding, so it works while a workspace's embeddings are being rebuilt and for documents whose embedding failed.

use super::{ANN_CANDIDATE_LIMIT, SearchHit, SearchQuery, SearchRow, entity_scope};
use crate::error::{ResultExt, YorishiroError};
use sea_orm::sea_query::{Alias, Expr, ExprTrait, LikeExpr, Order, extension::postgres::PgExpr};
use sea_orm::{ConnectionTrait, FromQueryResult};
use serde_json::Value;
use uuid::Uuid;

/// Words beyond this many are ignored so one query cannot build an unbounded predicate.
const MAX_TERMS: usize = 8;

/// Escapes the characters `LIKE` treats as wildcards.
fn like_pattern(term: &str) -> String {
    let mut escaped = String::with_capacity(term.len() + 2);
    escaped.push('%');
    for character in term.chars() {
        if matches!(character, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped.push('%');
    escaped
}

/// Finds the workspace's entities whose data contains every word of `text`, most recently updated first.
///
/// The content filter and limit apply after at most [`ANN_CANDIDATE_LIMIT`] matches, as in semantic search.
pub(super) async fn search(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    text: &str,
    query: &SearchQuery,
) -> Result<Vec<SearchHit>, YorishiroError> {
    let terms: Vec<&str> = text.split_whitespace().take(MAX_TERMS).collect();
    if terms.is_empty() {
        return Err(YorishiroError::ValidationFailed {
            message: "query_text must contain a word to search for".into(),
            details: vec![],
            hint: "pass at least one non-blank word".into(),
        });
    }
    let backend = conn.get_database_backend();
    let mut select = entity_scope(workspace_id, query);
    for term in terms {
        let data = Expr::col((Alias::new("e"), Alias::new("data")));
        let predicate = match backend {
            // PostgreSQL's LIKE already escapes with a backslash.
            sea_orm::DatabaseBackend::Postgres => {
                data.cast_as(Alias::new("text")).ilike(like_pattern(term))
            }
            // SQLite has no default escape character, and its LIKE ignores ASCII case.
            _ => data.like(LikeExpr::new(like_pattern(term)).escape('\\')),
        };
        select.and_where(predicate);
    }
    if backend == sea_orm::DatabaseBackend::Postgres
        && let Some(prefilter) = &query.prefilter
    {
        select.and_where(
            Expr::col((Alias::new("e"), Alias::new("data"))).contains(Expr::val(prefilter.clone())),
        );
    }
    select
        .expr_as(Expr::cust("CAST(NULL AS DOUBLE PRECISION)"), "distance")
        .expr_as(Expr::val(true), "matches_filter")
        .order_by((Alias::new("e"), Alias::new("updated_at")), Order::Desc)
        .order_by((Alias::new("e"), Alias::new("id")), Order::Asc)
        .limit(
            if query.prefilter.is_some() && backend != sea_orm::DatabaseBackend::Postgres {
                super::PREFILTERED_SCAN_LIMIT
            } else {
                ANN_CANDIDATE_LIMIT.cast_unsigned()
            },
        );
    let mut rows = SearchRow::find_by_statement(backend.build(&select))
        .all(conn)
        .await
        .internal()?;
    if let Some(filter) = &query.filter {
        rows.retain(|row| crate::models::json_containment::contains(&row.entity.data, filter));
    }
    rows.retain(|row| super::passes_prefilter(query, &row.entity.data));
    let limit = std::cmp::max(query.limit, 1);
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let mut hits: Vec<SearchHit> = rows.into_iter().map(SearchRow::into_hit).collect();
    if query.omit_data {
        for hit in &mut hits {
            hit.entity.data = Value::Null;
        }
    }
    Ok(hits)
}
