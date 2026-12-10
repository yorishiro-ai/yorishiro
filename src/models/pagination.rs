//! The `limit`/`offset` pair every `list` function takes.

/// `limit`/`offset` of a list.
/// Without a `limit` a list returns everything; a cap is a choice of the caller, such as a page size in a UI.
/// A table's own `ListXQuery` embeds this alongside its own filters.
#[derive(Clone, Copy, Default)]
pub struct ListParams {
    pub limit: Option<i64>,
    pub offset: i64,
}

impl ListParams {
    #[must_use]
    pub fn new(limit: Option<i64>, offset: Option<i64>) -> Self {
        Self {
            limit,
            offset: offset.unwrap_or(0),
        }
    }

    /// A given limit is at least 1; without one the cap is the largest the databases take.
    /// SQLite rejects an `OFFSET` that has no `LIMIT`, so an absent limit is a number, not an absent clause.
    #[must_use]
    pub fn limit(&self) -> u64 {
        self.limit
            .map_or(i64::MAX, |limit| limit.max(1))
            .cast_unsigned()
    }

    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset.max(0).cast_unsigned()
    }
}
