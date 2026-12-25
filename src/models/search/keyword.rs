//! Keyword search: a case-insensitive substring match over the entity's stored data.
//!
//! It needs no embedding, so it works while a workspace's embeddings are being rebuilt and for documents whose embedding failed.

use super::{
    ANN_CANDIDATE_LIMIT, Excluded, PREFILTERED_SCAN_LIMIT, SearchHit, SearchQuery, SearchRow,
    entity_scope,
};
use crate::error::{ResultExt, YorishiroError};
use sea_orm::sea_query::{
    Alias, Expr, ExprTrait, LikeExpr, Order, SelectStatement, extension::postgres::PgExpr,
};
use sea_orm::{ConnectionTrait, FromQueryResult};
use serde_json::Value;
use uuid::Uuid;

/// A query may have this many words, so one query cannot build an unbounded predicate.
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

/// Whether the database can test this word against the stored JSON text without changing the answer.
/// A backslash or quote is written as an escape sequence there, and SQLite's `LIKE` folds only ASCII case, so those words are tested after decoding instead.
fn is_plain_ascii(term: &str) -> bool {
    term.is_ascii() && !term.contains(['\\', '"'])
}

/// Every string, number and boolean in the data, lowercased and joined, which is what a person reads.
fn readable_text(data: &Value) -> String {
    fn collect(value: &Value, out: &mut String) {
        match value {
            Value::String(text) => {
                out.push_str(&text.to_lowercase());
                out.push('\n');
            }
            Value::Number(number) => {
                out.push_str(&number.to_string());
                out.push('\n');
            }
            Value::Bool(flag) => {
                out.push_str(&flag.to_string());
                out.push('\n');
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, out)),
            Value::Object(fields) => fields.values().for_each(|item| collect(item, out)),
            Value::Null => {}
        }
    }
    let mut out = String::new();
    collect(data, &mut out);
    out
}

/// The records in scope that hold every word the database can test exactly, newest first.
fn matching(
    backend: sea_orm::DatabaseBackend,
    workspace_id: Uuid,
    terms: &[String],
    query: &SearchQuery,
) -> SelectStatement {
    let mut select = entity_scope(workspace_id, query);
    for term in terms.iter().filter(|term| is_plain_ascii(term)) {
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
    select
        .expr_as(
            Expr::val(Option::<f64>::None).cast_as(Alias::new("double precision")),
            "distance",
        )
        .expr_as(Expr::val(true), "matches_filter")
        .order_by((Alias::new("e"), Alias::new("updated_at")), Order::Desc)
        .order_by((Alias::new("e"), Alias::new("id")), Order::Asc)
        .limit(PREFILTERED_SCAN_LIMIT);
    select
}

/// Runs a scan and keeps the rows whose decoded values hold every word.
/// The flag is false when the scan reached its limit, so records may be left unread.
async fn fetch(
    conn: &impl ConnectionTrait,
    select: &SelectStatement,
    terms: &[String],
) -> Result<(Vec<SearchRow>, bool), YorishiroError> {
    let mut rows = SearchRow::find_by_statement(conn.get_database_backend().build(select))
        .all(conn)
        .await
        .internal()?;
    let complete = (rows.len() as u64) < PREFILTERED_SCAN_LIMIT;
    rows.retain(|row| {
        let readable = readable_text(&row.entity.data);
        terms
            .iter()
            .all(|term| str::contains(&readable, term.as_str()))
    });
    Ok((rows, complete))
}

/// Finds the workspace's entities whose data contains every word of `text`, most recently updated first.
///
/// The database narrows by the words it can test exactly, and the rest is decided on the decoded values, so a word with a backslash, a quote or a non-ASCII letter matches as a person would expect.
/// The prefilter applies first, then at most [`ANN_CANDIDATE_LIMIT`] matches remain, and only then the content filter and the limit, as in semantic search.
pub(super) async fn search(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    text: &str,
    query: &SearchQuery,
) -> Result<(Vec<SearchHit>, Option<Excluded>), YorishiroError> {
    let terms: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return Err(YorishiroError::ValidationFailed {
            message: "query_text must contain a word to search for".into(),
            details: vec![],
            hint: "pass at least one non-blank word".into(),
        });
    }
    if terms.len() > MAX_TERMS {
        return Err(YorishiroError::ValidationFailed {
            message: format!("query_text may have at most {MAX_TERMS} words"),
            details: vec![],
            hint: "search for fewer words".into(),
        });
    }
    let backend = conn.get_database_backend();
    let prefilter_in_sql = backend == sea_orm::DatabaseBackend::Postgres;
    let contains = query.prefilter.as_ref().map(|prefilter| {
        Expr::col((Alias::new("e"), Alias::new("data"))).contains(Expr::val(prefilter.clone()))
    });
    let mut select = matching(backend, workspace_id, &terms, query);
    if let Some(contains) = contains.clone().filter(|_| prefilter_in_sql) {
        select.and_where(contains);
    }
    let (mut rows, complete) = fetch(conn, &select, &terms).await?;
    let excluded = match contains {
        // PostgreSQL left the excluded records out of the scan above, so they are counted by the opposite condition.
        Some(contains) if prefilter_in_sql => {
            let mut select = matching(backend, workspace_id, &terms, query);
            select.and_where(contains.not());
            let (excluded, complete) = fetch(conn, &select, &terms).await?;
            Some(Excluded {
                count: excluded.len() as u64,
                exact: complete,
            })
        }
        // The word check above shrank the rows, so whether the scan read everything comes from the scan itself.
        _ => super::retain_prefiltered(query, &mut rows).map(|excluded| Excluded {
            exact: complete,
            ..excluded
        }),
    };
    rows.truncate(usize::try_from(ANN_CANDIDATE_LIMIT).unwrap_or(usize::MAX));
    if let Some(filter) = &query.filter {
        rows.retain(|row| crate::models::json_containment::contains(&row.entity.data, filter));
    }
    let limit = std::cmp::max(query.limit, 1);
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let mut hits: Vec<SearchHit> = rows.into_iter().map(SearchRow::into_hit).collect();
    if query.omit_data {
        for hit in &mut hits {
            hit.entity.data = Value::Null;
        }
    }
    Ok((hits, excluded))
}
